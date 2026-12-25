use std::borrow::Cow;
use std::time::{Duration, Instant};

use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_protocol::tui::TranscriptViewMode;
use unicode_width::UnicodeWidthStr as _;

use super::super::{
    DiffStats, HeaderBadge, HeaderParts, ToolCallCtx, ToolCallView, build_header_line,
    format_duration, render_tool_call,
};
use super::{default_call, line_width, render_lines_at};
use crate::app::ToolCallStatus;
use crate::style::config::{TuiGlyphsConfig, load_builtin_tui_preset, resolve_tui_config};
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::line_text;
use crate::{expand_tabs, strip_ansi_and_controls};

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
fn badge_suppresses_tautological_previews_and_counts_ok_lines() {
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
        running_glyph: "*",
        inner_width: 80,
        ascii: false,
        now: Instant::now(),
    };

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
fn explicit_summary_and_preview_strip_ansi_and_control_sequences() {
    let status = ToolCallStatus::Ok(String::new());
    let display = ToolDisplay::default()
        .with_summary(concat!("\x1b[31m", "src/lib.rs", "\x1b[0m\t\n"))
        .with_preview("\x1b]0;osc\x073\tmatches");
    let lines = render_lines_at(
        ToolCallView {
            display: Some(&display),
            ..default_call("grep", "", &status)
        },
        80,
        false,
        false,
        Instant::now(),
    );
    assert_eq!(lines, vec!["▸  ✓ grep src/lib.rs  3 matches"]);

    let ansi_only_summary = ToolDisplay::default().with_summary("\x1b[31m\x1b[0m   ");
    let fallback_lines = render_lines_at(
        ToolCallView {
            summary: Some(concat!("\x1b[32m", "fallback.rs", "\x1b[0m")),
            display: Some(&ansi_only_summary),
            ..default_call("read", "", &status)
        },
        80,
        false,
        false,
        Instant::now(),
    );
    assert_eq!(fallback_lines, vec!["▸  ✓ read fallback.rs"]);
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
        Some("1m")
    );
    assert_eq!(
        format_duration(Duration::from_secs(72)).as_deref(),
        Some("1m12s")
    );
    assert_eq!(
        format_duration(Duration::from_secs(3600)).as_deref(),
        Some("1h")
    );
}

#[test]
fn running_tool_call_duration_uses_ctx_clock() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let started_at = Instant::now();
    let running_status = ToolCallStatus::Running(None);
    let view = ToolCallView {
        name: "bash",
        arguments: r#"{"command":"cargo test"}"#,
        summary: Some("cargo test"),
        status: &running_status,
        display: None,
        started_at: Some(started_at),
        duration: None,
    };

    for (elapsed_ms, expected_header) in [
        (0, "▸  * bash cargo test"),
        (999, "▸  * bash cargo test"),
        (2_400, "▸  * bash cargo test  2.4s"),
    ] {
        let mut out = Vec::new();
        render_tool_call(
            &mut out,
            view,
            ToolCallCtx {
                render: RenderCtx {
                    width: 80,
                    theme: &theme,
                    expanded: false,
                    transcript_view: TranscriptViewMode::Normal,
                },
                glyphs: &glyphs,
                running_glyph: "*",
                inner_width: 80,
                ascii: true,
                now: started_at + Duration::from_millis(elapsed_ms),
            },
        );
        assert_eq!(
            line_text(&out[0]),
            expected_header,
            "unexpected header for elapsed_ms={elapsed_ms}"
        );
    }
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
            transcript_view: TranscriptViewMode::Normal,
        },
        glyphs: &glyphs,
        running_glyph: "⠋",
        inner_width: 60,
        ascii: false,
        now: Instant::now(),
    };

    let add_only = ToolDisplay {
        summary: None,
        preview: None,
        blocks: vec![DisplayBlock::Diff {
            path: None,
            lang: None,
            start_line: None,
            additions: Some(5),
            deletions: None,
            old_text: None,
            new_text: None,
            content: String::new(),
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
            start_line: None,
            additions: None,
            deletions: Some(3),
            old_text: None,
            new_text: None,
            content: String::new(),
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
fn running_tool_call_live_progress_renders_single_line_badge_sanitizes_and_supports_ascii() {
    let fixture = LiveProgressFixture::new();
    let running_style = fixture.theme.tool.running;
    let status =
        ToolCallStatus::Running(Some(concat!("\x1b[31m", "turn 1\n·\tread\x1b[0m").into()));
    let view = fixture.view(&status, r#"{"prompt":"audit crate"}"#, Some("audit crate"));

    let mut unicode_out = Vec::new();
    render_tool_call(&mut unicode_out, view, fixture.ctx(80, false));
    assert_eq!(unicode_out.len(), 1);
    assert_eq!(
        line_text(&unicode_out[0]),
        "▸  ⠋ invoke_subagent audit crate  turn 1 · read  2.4s"
    );
    assert!(
        unicode_out[0]
            .spans
            .iter()
            .any(|span| span.content == "turn 1 · read" && span.style == running_style)
    );

    let mut ascii_out = Vec::new();
    render_tool_call(&mut ascii_out, view, fixture.ctx(80, true));
    assert_eq!(ascii_out.len(), 1);
    let ascii_line = line_text(&ascii_out[0]);
    assert!(ascii_line.is_ascii(), "expected pure ASCII: {ascii_line:?}");
    assert_eq!(
        ascii_line,
        ">  * invoke_subagent audit crate  turn 1 | read  2.4s"
    );
    assert!(
        ascii_out[0]
            .spans
            .iter()
            .any(|span| span.content == "turn 1 | read" && span.style == running_style)
    );

    let blank_status = ToolCallStatus::Running(Some("\x1b[31m   \n\t \x1b[0m".into()));
    let mut blank_out = Vec::new();
    render_tool_call(
        &mut blank_out,
        fixture.view(
            &blank_status,
            r#"{"prompt":"audit crate"}"#,
            Some("audit crate"),
        ),
        fixture.ctx(80, false),
    );
    assert_eq!(blank_out.len(), 1);
    assert_eq!(
        line_text(&blank_out[0]),
        "▸  ⠋ invoke_subagent audit crate  2.4s"
    );
}

#[test]
fn running_tool_call_live_progress_fits_narrow_to_wide_widths() {
    let fixture = LiveProgressFixture::new();
    let status =
        ToolCallStatus::Running(Some(concat!("\x1b[31m", "turn 1\n·\tread\x1b[0m").into()));

    for ascii in [false, true] {
        for (arguments, summary) in [
            (r#"{"prompt":"audit crate"}"#, Some("audit crate")),
            ("", None),
        ] {
            let view = fixture.view(&status, arguments, summary);
            for width in 0..=80_u16 {
                let mut out = Vec::new();
                render_tool_call(&mut out, view, fixture.ctx(width, ascii));
                assert_eq!(
                    out.len(),
                    1,
                    "collapsed running row must stay 1 line (width={width}, ascii={ascii})"
                );
                let text = line_text(&out[0]);
                assert!(
                    text.width() <= usize::from(width),
                    "width overflow for width={width} ascii={ascii}: {text:?}"
                );
                if ascii {
                    assert!(
                        text.is_ascii(),
                        "ASCII mode emitted non-ASCII at width={width}: {text:?}"
                    );
                }
            }
        }
    }
}

struct LiveProgressFixture {
    theme: Theme,
    unicode_glyphs: TuiGlyphsConfig,
    ascii_glyphs: TuiGlyphsConfig,
    started_at: Instant,
    now: Instant,
}

impl LiveProgressFixture {
    fn new() -> Self {
        let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset exists");
        let ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
            .expect("resolve ascii preset");
        let started_at = Instant::now();
        Self {
            theme: Theme::default(),
            unicode_glyphs: TuiGlyphsConfig::default(),
            ascii_glyphs: ascii_cfg.glyphs,
            started_at,
            now: started_at + Duration::from_millis(2_400),
        }
    }

    const fn view<'a>(
        &self,
        status: &'a ToolCallStatus,
        arguments: &'a str,
        summary: Option<&'a str>,
    ) -> ToolCallView<'a> {
        ToolCallView {
            name: "invoke_subagent",
            arguments,
            summary,
            status,
            display: None,
            started_at: Some(self.started_at),
            duration: None,
        }
    }

    const fn ctx(&self, width: u16, ascii: bool) -> ToolCallCtx<'_> {
        ToolCallCtx {
            render: RenderCtx {
                width,
                theme: &self.theme,
                expanded: false,
                transcript_view: TranscriptViewMode::Normal,
            },
            glyphs: if ascii {
                &self.ascii_glyphs
            } else {
                &self.unicode_glyphs
            },
            running_glyph: if ascii { "*" } else { "⠋" },
            inner_width: width,
            ascii,
            now: self.now,
        }
    }
}
