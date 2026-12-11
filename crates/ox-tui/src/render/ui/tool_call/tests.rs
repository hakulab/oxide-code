use std::borrow::Cow;
use std::time::Duration;

use indoc::indoc;
use ox_protocol::display::{DisplayBlock, DisplayField, ToolDisplay};
use ratatui::style::Modifier;
use ratatui::text::Line;
use unicode_width::UnicodeWidthStr as _;

use super::{
    DiffStats, HeaderBadge, HeaderParts, ToolCallCtx, ToolCallView, build_header_line, digit_width,
    expand_tabs, format_duration, render_tool_call, strip_ansi_and_controls, summarize_args,
};
use crate::app::ToolCallStatus;
use crate::style::config::{TuiGlyphsConfig, load_builtin_tui_preset, resolve_tui_config};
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
        for &(name, target, preview) in &cases {
            let badges = [
                preview.map(|p| HeaderBadge::Text(Cow::Borrowed(p), theme.chrome.muted)),
                Some(HeaderBadge::Diff(DiffStats {
                    additions: Some(4),
                    deletions: Some(2),
                })),
            ];
            for badge in badges {
                for width in 0..=80 {
                    let line = build_header_line(
                        HeaderParts {
                            marker,
                            marker_style: theme.chrome.muted,
                            icon,
                            name,
                            header_style: theme.tool.ok,
                            target,
                            target_style: theme.tool.body,
                            badge: badge.clone(),
                            duration: Some("1.4s"),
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
                        && target.is_none_or(str::is_ascii)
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
}

#[test]
fn header_keeps_badge_intact_while_truncating_long_target() {
    let theme = Theme::default();
    let line = build_header_line(
        HeaderParts {
            marker: "▸",
            marker_style: theme.chrome.muted,
            icon: "✓",
            name: "patch",
            header_style: theme.tool.ok,
            target: Some("crates/ox-tui/src/render/ui/very_long_module_name_here.rs"),
            target_style: theme.tool.body,
            badge: Some(HeaderBadge::Text(
                Cow::Borrowed("+4 -2"),
                theme.chrome.muted,
            )),
            duration: None,
        },
        &theme,
        40,
        false,
    );
    let text = line_text(&line);
    assert!(text.width() <= 40, "line too wide: {text:?}");
    assert!(
        text.ends_with("  +4 -2"),
        "badge should remain intact: {text:?}"
    );
    assert!(
        text.contains('…'),
        "long target should be truncated with ellipsis: {text:?}"
    );
}

#[test]
fn header_keeps_badge_with_short_target_at_exact_fit_width() {
    let theme = Theme::default();
    // "▸  ✓ read a  2 lines" is exactly 20 columns wide.
    let line = build_header_line(
        HeaderParts {
            marker: "▸",
            marker_style: theme.chrome.muted,
            icon: "✓",
            name: "read",
            header_style: theme.tool.ok,
            target: Some("a"),
            target_style: theme.tool.body,
            badge: Some(HeaderBadge::Text(
                Cow::Borrowed("2 lines"),
                theme.chrome.muted,
            )),
            duration: None,
        },
        &theme,
        20,
        false,
    );
    assert_eq!(line_text(&line), "▸  ✓ read a  2 lines");
}

#[test]
fn summarize_args_formats_scalars_arrays_and_single_key_objects() {
    assert_eq!(summarize_args(""), (None, None));
    assert_eq!(summarize_args("   "), (None, None));
    assert_eq!(summarize_args("{}"), (None, None));
    assert_eq!(summarize_args(" { } "), (None, None));

    // Single-key string drops `key=` noise and omits overflow when single-line.
    assert_eq!(
        summarize_args(r#"{"path":"src/lib.rs"}"#),
        (Some("src/lib.rs".into()), None)
    );

    // Single-key multiline string emits a titled Text overflow block.
    let (target, overflow) = summarize_args(r#"{"script":"echo a\necho b"}"#);
    assert_eq!(target.as_deref(), Some("echo a echo b"));
    assert_eq!(
        overflow,
        Some(DisplayBlock::Text {
            title: Some("script".into()),
            content: "echo a\necho b".into(),
            is_error: false,
            truncated: false,
            omitted_lines: None,
        })
    );

    // Single-key string array uses shell-token formatting with zero overflow.
    assert_eq!(
        summarize_args(r#"{"argv":["cargo","check"]}"#),
        (Some("cargo check".into()), None)
    );

    // Single-key scalars keep `key=value` with zero overflow.
    assert_eq!(summarize_args(r#"{"k":1}"#), (Some("k=1".into()), None));
    assert_eq!(
        summarize_args(r#"{"force":true}"#),
        (Some("force=true".into()), None)
    );
    assert_eq!(
        summarize_args(r#"{"empty":null}"#),
        (Some("empty=null".into()), None)
    );

    // Top-level JSON string arrays use shell-token quoting.
    assert_eq!(
        summarize_args(r#"["cargo","check"]"#),
        (Some("cargo check".into()), None)
    );
    assert_eq!(
        summarize_args(r#"["rg","foo bar","src"]"#),
        (Some(r#"rg "foo bar" src"#.into()), None)
    );

    // Top-level short scalar array formats as comma-separated scalars.
    assert_eq!(summarize_args("[1, 2, 3]"), (Some("1, 2, 3".into()), None));

    // Complex array shows `[N items]` and pretty JSON Code block.
    let (target, overflow) = summarize_args(r#"[{"a":1},{"b":2}]"#);
    assert_eq!(target.as_deref(), Some("[2 items]"));
    assert!(matches!(
        overflow.as_ref(),
        Some(DisplayBlock::Code {
            lang: Some(lang),
            title: Some(title),
            ..
        }) if lang == "json" && title == "args"
    ));
}

#[test]
fn summarize_args_eliminates_duplication_for_multi_key_objects_and_raw_text() {
    // Multi-key object with all lossless values emits NO overflow block.
    assert_eq!(
        summarize_args(r#"{"limit":5,"query":"tool display","tags":["tui","core"]}"#),
        (
            Some(r#"limit=5 query="tool display" tags=[tui, core]"#.into()),
            None
        )
    );

    // Multi-key object with >3 keys marks `+1` and only puts the overflow key in Fields.
    let (target, overflow) = summarize_args(r#"{"a":"","b":"hello world","c":[1,2],"d":{"x":1}}"#);
    assert_eq!(
        target.as_deref(),
        Some(r#"a="" b="hello world" c=[1, 2] +1"#)
    );
    assert_eq!(
        overflow,
        Some(DisplayBlock::Fields {
            title: None,
            fields: vec![DisplayField {
                key: "d".into(),
                value: r#"{"x":1}"#.into(),
            }],
        })
    );

    // Multi-key object with nested object excludes lossless sibling keys from overflow.
    let (target, overflow) = summarize_args(r#"{"flag":true,"n":7,"obj":{"k":1,"m":2}}"#);
    assert_eq!(target.as_deref(), Some("flag=true n=7 obj={2}"));
    assert_eq!(
        overflow,
        Some(DisplayBlock::Fields {
            title: None,
            fields: vec![DisplayField {
                key: "obj".into(),
                value: r#"{"k":1,"m":2}"#.into(),
            }],
        })
    );

    // Multi-key object with >4 scalar array formats overflow cleanly without JSON brackets.
    let (target, overflow) = summarize_args(r#"{"limit":5,"tags":["a","b","c","d","e"]}"#);
    assert_eq!(target.as_deref(), Some("limit=5 tags=[5]"));
    assert_eq!(
        overflow,
        Some(DisplayBlock::Fields {
            title: None,
            fields: vec![DisplayField {
                key: "tags".into(),
                value: "a, b, c, d, e".into(),
            }],
        })
    );

    // Raw non-JSON text only emits `args` block when multiline or truncated.
    assert_eq!(
        summarize_args("single line raw"),
        (Some("single line raw".into()), None)
    );
    let (target, overflow) = summarize_args("raw\n  arg\tvalue");
    assert_eq!(target.as_deref(), Some("raw arg value"));
    assert_eq!(
        overflow,
        Some(DisplayBlock::Text {
            title: Some("args".into()),
            content: "raw\n  arg\tvalue".into(),
            is_error: false,
            truncated: false,
            omitted_lines: None,
        })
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
    assert_eq!(line_text(&out[1]), r#"   │ package = "ox""#);

    // Display with only an empty block on Error falls back to raw error.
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
    assert_eq!(line_text(&err_out[1]), "   │ permission denied");
    assert_eq!(err_out[1].spans[1].style, theme.tool.error);

    // Running with explicit summary omits redundant body lines; overflow args still render.
    let running_status = ToolCallStatus::Running;
    let mut run_out = Vec::new();
    render_tool_call(
        &mut run_out,
        ToolCallView {
            name: "fetch",
            arguments: r#"{"a":1,"b":2,"c":3,"url":"https://example.com"}"#,
            summary: None,
            status: &running_status,
            display: None,
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(run_out.len(), 2);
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
    assert_eq!(line_text(&solo_out[1]), "   │ fallback line");

    // Followed by a real block: emits no stray separator gutter before the real block.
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
    assert_eq!(line_text(&paired_out[1]), "   │ real body");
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
            started_at: None,
            duration: None,
        },
        ctx,
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts.len(), 3, "no spurious trailing gutter row: {texts:?}");
    assert_eq!(texts[1], "   │ first line");
    assert_eq!(texts[2], "   │ second line");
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
    assert_eq!(texts[1], "   │  9 │ let a = 1;");
    assert_eq!(texts[2], "   │ 10 │ let b = 2;");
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
        ("running", ToolCallStatus::Running),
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
        };

        for (status_name, status) in &statuses {
            let icon = match status {
                ToolCallStatus::Ok(_) => glyphs.tool_ok.as_str(),
                ToolCallStatus::Error(_) => glyphs.tool_error.as_str(),
                ToolCallStatus::Running => running_glyph,
            };

            let (arguments, summary) = if matches!(status, ToolCallStatus::Running) {
                (r#"{"a":1,"b":2,"c":3,"cmd":"cargo test"}"#, None)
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
                glyphs.tool_expanded.width() + 2,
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
         }"
    };
    let display = ToolDisplay::default()
        .with_summary("src/lib.rs")
        .with_preview("+2 -1")
        .with_block(DisplayBlock::Diff {
            path: Some("src/lib.rs".into()),
            lang: Some("rs".into()),
            additions: Some(2),
            deletions: Some(1),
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
    assert_eq!(texts[0], "▾  ✓ edit src/lib.rs  +2 -1  1.4s");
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
    assert_eq!(texts[1], "   │  9   fn first() {");
    assert_eq!(texts[2], "   │ 10 -     let a = 1;");
    assert_eq!(texts[3], "   │ 10 +     let a = 2;");
    assert_eq!(texts[4], "   │ 11   }");
    assert_eq!(texts[5], "   │  ⋮");
    assert_eq!(texts[6], "   │ 40   fn second() {");
    assert_eq!(texts[7], "   │ 41 +     let b = 3;");
    assert_eq!(texts[8], "   │ 42   }");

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
    };

    for lang in [Some("rs"), None] {
        let display = ToolDisplay::default().with_block(DisplayBlock::Diff {
            path: Some("src/lib.rs".into()),
            lang: lang.map(str::to_owned),
            additions: Some(1),
            deletions: Some(1),
            content: indoc! {"
                @@ -1,2 +1,2 @@
                -let old = 1;
                +let new = 2;
                 unchanged"
            }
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
        additions: Some(1),
        deletions: Some(1),
        content: "-old\n+new\ncontext".into(),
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
        },
    );
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts[1], "   │ other.txt +1 -1");
    assert_eq!(texts[2], "   │ -old");
    assert_eq!(texts[3], "   │ +new");

    let hunk_diff = ToolDisplay::default().with_block(DisplayBlock::Diff {
        path: Some("src/lib.rs".into()),
        lang: Some("rs".into()),
        additions: Some(1),
        deletions: Some(1),
        content: indoc! {"
            @@ -100,2 +100,2 @@
            -fn old_name() {}
            +fn new_name() {}"
        }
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
        (false, Some(1), "   │ \u{2026} +1 more line"),
        (false, Some(42), "   │ \u{2026} +42 more lines"),
        (false, None, "   │ \u{2026} (truncated)"),
        (true, Some(1), "   | ... +1 more line"),
        (true, Some(7), "   | ... +7 more lines"),
        (true, None, "   | ... (truncated)"),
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
            },
        );
        assert_eq!(line_text(out.last().expect("notice line")), expected);
    }
}

#[test]
fn collapsed_error_excerpt_aligns_under_icon_col_in_unicode_and_ascii() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let status = ToolCallStatus::Error(
        concat!("\x1b[31m", "permission denied", "\x1b[0m\nsecond line").into(),
    );

    for (ascii, expected_prefix) in [(false, "   └ "), (true, "   `- ")] {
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
    };

    // Bash stderr block wins over raw `stderr:\n...` header line for collapsed error excerpt.
    let bash_status =
        ToolCallStatus::Error("stderr:\nfatal: not a git repo\n[exit status: 128]".into());
    let bash_display = ToolDisplay::default()
        .with_summary("git status")
        .with_preview("exit 128")
        .with_block(DisplayBlock::Text {
            title: None,
            content: "fatal: not a git repo".into(),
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
    assert_eq!(line_text(&bash_out[0]), "▸  ✗ bash git status  exit 128");
    assert_eq!(line_text(&bash_out[1]), "   └ fatal: not a git repo");

    // Tautological "error" preview is suppressed; duplicate excerpt equal to badge is suppressed.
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
    assert_eq!(line_text(&mcp_out[0]), "▸  ✗ mcp query");
    assert_eq!(line_text(&mcp_out[1]), "   └ timeout");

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
    assert_eq!(line_text(&dup_out[0]), "▸  ✗ mcp query  Timeout");
}

#[test]
fn badge_suppresses_tautological_previews_and_counts_ok_lines() {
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
    };

    // Tautological "ok" preview falls back to line count; empty Ok omits badge.
    let ok_status = ToolCallStatus::Ok("first\nsecond".into());
    let ok_display = ToolDisplay::default().with_preview("ok");
    let mut ok_out = Vec::new();
    render_tool_call(
        &mut ok_out,
        ToolCallView {
            name: "ping",
            arguments: "",
            summary: None,
            status: &ok_status,
            display: Some(&ok_display),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(line_text(&ok_out[0]), "▸  ✓ ping  2 lines");

    let empty_ok = ToolCallStatus::Ok(String::new());
    let mut empty_out = Vec::new();
    render_tool_call(
        &mut empty_out,
        ToolCallView {
            name: "noop",
            arguments: "",
            summary: None,
            status: &empty_ok,
            display: None,
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert_eq!(line_text(&empty_out[0]), "▸  ✓ noop");
}

#[test]
fn tab_expansion_ansi_stripping_and_duration_formatting_work_cleanly() {
    assert_eq!(expand_tabs("a\tb"), "a    b");
    assert_eq!(expand_tabs("plain"), "plain");

    assert_eq!(
        strip_ansi_and_controls(concat!(
            "\x1b[31m",
            "red",
            "\x1b[0m\x1b]8;;https://example.com\x07",
            "link",
            "\x1b]8;;\x07\r\x07\tkeep"
        )),
        "redlink\tkeep"
    );
    assert_eq!(
        strip_ansi_and_controls(concat!(
            "\x1b]0;title\x1b\\",
            "\x1b[32m",
            "日本語 🚀",
            "\x1b[0m"
        )),
        "日本語 🚀"
    );
    assert_eq!(strip_ansi_and_controls("pre\x1b["), "pre");
    assert_eq!(strip_ansi_and_controls("pre\x1b]unterminated"), "pre");
    assert_eq!(strip_ansi_and_controls("pre\x1b"), "pre");

    assert_eq!(format_duration(Duration::from_millis(999)), None);
    assert_eq!(
        format_duration(Duration::from_secs(1)).as_deref(),
        Some("1.0s")
    );
    assert_eq!(
        format_duration(Duration::from_millis(1450)).as_deref(),
        Some("1.4s")
    );
    assert_eq!(
        format_duration(Duration::from_millis(59_999)).as_deref(),
        Some("59.9s")
    );
    assert_eq!(
        format_duration(Duration::from_secs(60)).as_deref(),
        Some("1m 0s")
    );
    assert_eq!(
        format_duration(Duration::from_secs(72)).as_deref(),
        Some("1m 12s")
    );
    assert_eq!(
        format_duration(Duration::from_secs(3600)).as_deref(),
        Some("1h 0m")
    );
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
    assert_eq!(json_texts[1], "   │ {");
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
    assert_eq!(line_text(&ansi_out[1]), "   │ ok    val");
}

#[test]
fn summarize_args_handles_json_scalars_empty_collections_and_control_strings() {
    assert_eq!(summarize_args(r#""   ""#), (None, None));
    let (str_target, str_overflow) = summarize_args(r#""line1\nline2""#);
    assert_eq!(str_target.as_deref(), Some("line1 line2"));
    assert!(matches!(str_overflow, Some(DisplayBlock::Text { .. })));
    assert_eq!(summarize_args("42"), (Some("42".to_owned()), None));
    assert_eq!(summarize_args("false"), (Some("false".to_owned()), None));
    assert_eq!(summarize_args("null"), (Some("null".to_owned()), None));

    let (ctrl_target, ctrl_overflow) = summarize_args(r#"{"k":"\u0007\u0008"}"#);
    assert_eq!(ctrl_target.as_deref(), Some(r#"k="""#));
    assert!(matches!(ctrl_overflow, Some(DisplayBlock::Text { .. })));

    let long_key = "k".repeat(super::MAX_SUMMARY_CHARS + 10);
    let long_scalar_json = format!(r#"{{"{long_key}": 12345}}"#);
    let (long_target, long_overflow) = summarize_args(&long_scalar_json);
    assert!(long_target.is_some());
    assert!(matches!(long_overflow, Some(DisplayBlock::Fields { .. })));

    let (nested_target, nested_overflow) = summarize_args(r#"{"cfg":{"a":1,"b":2}}"#);
    assert_eq!(nested_target.as_deref(), Some("cfg={2}"));
    assert!(matches!(
        &nested_overflow,
        Some(DisplayBlock::Code {
            lang: Some(lang),
            ..
        }) if lang == "json"
    ));

    assert_eq!(
        summarize_args(r#"{"empty":{}}"#),
        (Some("empty={}".to_owned()), None)
    );
    assert_eq!(
        summarize_args(r#"{"list":[]}"#),
        (Some("list=[]".to_owned()), None)
    );
}

#[test]
fn summarize_args_handles_multi_key_overflow_and_complex_arrays() {
    let long_val = "x".repeat(super::MAX_SUMMARY_CHARS + 10);
    let first_over = format!(r#"{{"first":"{long_val}","second":false}}"#);
    let (target, overflow) = summarize_args(&first_over);
    assert!(target.as_deref().is_some_and(|s| s.ends_with("+1")));
    let Some(DisplayBlock::Fields { fields, .. }) = overflow else {
        panic!("expected Fields overflow");
    };
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[1].key, "second");
    assert_eq!(fields[1].value, "false");

    let mid_val = "y".repeat(super::MAX_SUMMARY_CHARS / 2 + 10);
    let second_over = format!(r#"{{"a":"{mid_val}","b":"{mid_val}","c":1}}"#);
    let (target2, overflow2) = summarize_args(&second_over);
    assert!(target2.as_deref().is_some_and(|s| s.ends_with("+2")));
    assert!(matches!(overflow2, Some(DisplayBlock::Fields { .. })));

    let (ctrl_arr_target, ctrl_arr_overflow) =
        summarize_args(r#"{"a_tags":["ok","bad\nline"],"b_objs":[{"x":1}],"c_ctrl":"\u0007"}"#);
    assert_eq!(
        ctrl_arr_target.as_deref(),
        Some(r#"a_tags=[2] b_objs=[1] c_ctrl="""#)
    );
    assert_eq!(
        summarize_args(r#"{"a":"plain","b":1}"#),
        (Some("a=plain b=1".to_owned()), None)
    );
    assert!(matches!(
        ctrl_arr_overflow,
        Some(DisplayBlock::Fields { .. })
    ));

    let (scalar_arr_target, scalar_arr_overflow) =
        summarize_args(r#"{"a":1,"b":2,"c":3,"z_arr":[1,false,"hi"]}"#);
    assert_eq!(scalar_arr_target.as_deref(), Some("a=1 b=2 c=3 +1"));
    let Some(DisplayBlock::Fields { fields, .. }) = scalar_arr_overflow else {
        panic!("expected Fields overflow for omitted scalar array");
    };
    assert_eq!(fields[0].value, "1, false, hi");
}

#[test]
fn summarize_args_handles_empty_mixed_and_truncated_arrays() {
    assert_eq!(summarize_args("[]"), (Some("[]".to_owned()), None));

    let (mixed_target, mixed_overflow) = summarize_args(r#"["", "line1\nline2", 42, false]"#);
    assert_eq!(
        mixed_target.as_deref(),
        Some(r#""", line1 line2, 42, false"#)
    );
    assert!(matches!(mixed_overflow, Some(DisplayBlock::Text { .. })));

    let (single_obj_target, single_obj_overflow) = summarize_args(r#"[{"a":1}]"#);
    assert_eq!(single_obj_target.as_deref(), Some("[1 item]"));
    assert!(matches!(
        single_obj_overflow,
        Some(DisplayBlock::Code { .. })
    ));

    let (str_arr_target, str_arr_overflow) =
        summarize_args(r#"["", "\u0007", "hello world", "line1\nline2"]"#);
    assert_eq!(
        str_arr_target.as_deref(),
        Some(r#""" "" "hello world" "line1 line2""#)
    );
    let Some(DisplayBlock::Text { content, .. }) = str_arr_overflow else {
        panic!("expected Text overflow for lossy string array");
    };
    assert!(content.contains("\"hello world\""));
}

#[test]
fn badge_covers_diff_only_stats_and_error_preview_override() {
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
    };

    let add_only = ToolDisplay {
        summary: None,
        preview: None,
        blocks: vec![DisplayBlock::Diff {
            path: None,
            lang: None,
            content: String::new(),
            additions: Some(5),
            deletions: None,
            truncated: false,
            omitted_lines: None,
        }],
    };
    let del_only = ToolDisplay {
        summary: None,
        preview: Some("patch rejected".into()),
        blocks: vec![DisplayBlock::Diff {
            path: None,
            lang: None,
            content: String::new(),
            additions: None,
            deletions: Some(3),
            truncated: false,
            omitted_lines: None,
        }],
    };

    let ok = ToolCallStatus::Ok(String::new());
    let mut add_out = Vec::new();
    render_tool_call(
        &mut add_out,
        ToolCallView {
            name: "edit",
            arguments: "",
            summary: None,
            status: &ok,
            display: Some(&add_only),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert!(line_text(&add_out[0]).contains("+5"));

    let err = ToolCallStatus::Error("raw failure".into());
    let mut del_err_out = Vec::new();
    render_tool_call(
        &mut del_err_out,
        ToolCallView {
            name: "edit",
            arguments: "",
            summary: None,
            status: &err,
            display: Some(&del_only),
            started_at: None,
            duration: None,
        },
        ctx,
    );
    assert!(line_text(&del_err_out[0]).contains("patch rejected"));
    assert!(line_text(&del_err_out[1]).contains("raw failure"));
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

#[test]
fn diff_markdown_and_ansi_sanitization_cover_meta_lines_truncation_and_escapes() {
    assert_eq!(strip_ansi_and_controls("\x1b(B hello\x1b7"), " hello");
    assert_eq!(super::sanitize_body_line("\x1b[31m red\x1b[0m"), " red");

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
    };

    let diff_display = ToolDisplay {
        summary: None,
        preview: None,
        blocks: vec![
            DisplayBlock::Diff {
                path: None,
                lang: None,
                content: "@@ -1,3 +1,3 @@\n\n+added\n\\ No newline at end of file\n@@ -10,1 +10,1 @@\n-old\n+new"
                    .into(),
                additions: Some(2),
                deletions: Some(1),
                truncated: false,
                omitted_lines: None,
            },
            DisplayBlock::Diff {
                path: Some("fallback".into()),
                lang: None,
                content: "--- a.rs\n+++ b.rs\n@@ invalid\n+plus\n-minus".into(),
                additions: None,
                deletions: None,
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
