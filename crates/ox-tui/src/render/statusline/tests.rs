use ox_core::agent::AgentEvent;
use ox_core::client::Usage;
use ox_core::compaction::CompactionTrigger;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::{
    ContextInput, ContextThresholds, MAX_EXTERNAL_STATUSLINE_LINES, ModelInput, SegmentStyle,
    StatusContext, StatusLineConfig, StatusLineContextWindowInput, StatusLineCurrentUsageInput,
    StatusLineInput, StatusLineStyle, StatusSegment, WorkspaceInput, build_statusline,
    build_statusline_lines, parse_ansi_line, parse_ansi_lines, render_statusline,
    run_statusline_command, statusline_height,
};
use crate::app::{App, AppStatus};
use crate::style::config::{
    TuiConfig, TuiGlyphsConfig, load_builtin_tui_preset, resolve_tui_config,
};
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::line_text;

fn render_ctx(theme: &Theme, expanded: bool) -> RenderCtx<'_> {
    RenderCtx {
        width: 80,
        theme,
        expanded,
    }
}

fn render_statusline_buf(app: &App, theme: &Theme, width: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(width, 1)).expect("test terminal");
    _ = term
        .draw(|frame| {
            render_statusline(
                app,
                render_ctx(theme, false),
                frame,
                Rect::new(0, 0, width, 1),
            );
        })
        .expect("draw statusline");
    term.backend().buffer().clone()
}

fn context_span_text_and_style(app: &App, theme: &Theme) -> (String, Style) {
    let line = build_statusline(app, render_ctx(theme, false), 80);
    let span = line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    (span.content.to_string(), span.style)
}

fn sample_input(cwd: impl Into<String>) -> StatusLineInput {
    StatusLineInput {
        cwd: cwd.into(),
        workspace: WorkspaceInput {
            current_dir: "/tmp".into(),
        },
        model: ModelInput {
            id: "m".into(),
            display_name: None,
        },
        context: ContextInput {
            used_tokens: 0,
            window_size: None,
        },
        context_window: None,
        status: "idle".into(),
    }
}

#[test]
fn default_config_uses_model_context_and_expanded_without_transient_status() {
    let cfg = StatusLineConfig::default();
    assert_eq!(cfg.command, None);
    assert_eq!(cfg.style, StatusLineStyle::Pill);
    assert_eq!(cfg.left, vec![StatusSegment::Model, StatusSegment::Context]);
    assert_eq!(cfg.right, vec![StatusSegment::Expanded]);
}

#[test]
fn with_command_and_with_segments_construct_expected_configs() {
    let cmd_cfg = StatusLineConfig::with_command(vec!["my-statusline".into()]);
    assert_eq!(cmd_cfg.command, Some(vec!["my-statusline".into()]));

    let seg_cfg = StatusLineConfig::with_segments(
        vec![StatusSegment::Context, StatusSegment::Model],
        vec![StatusSegment::Status],
    );
    assert_eq!(seg_cfg.command, None);
    assert_eq!(
        seg_cfg.left,
        vec![StatusSegment::Context, StatusSegment::Model]
    );
    assert_eq!(seg_cfg.right, vec![StatusSegment::Status]);
}

#[test]
fn run_statusline_command_passes_json_and_reads_stdout() {
    let input = StatusLineInput {
        cwd: "/tmp/repo".into(),
        workspace: WorkspaceInput {
            current_dir: "/tmp/repo".into(),
        },
        model: ModelInput {
            id: "gemini-4-hydrogen".into(),
            display_name: Some("Gemini 4 Hydrogen".into()),
        },
        context: ContextInput {
            used_tokens: 12_000,
            window_size: Some(200_000),
        },
        context_window: Some(StatusLineContextWindowInput {
            context_window_size: 200_000,
            current_usage: StatusLineCurrentUsageInput {
                input_tokens: 12_000,
            },
        }),
        status: "idle".into(),
    };

    let out = run_statusline_command(&["cat".into()], &input).expect("run cat");
    let parsed: StatusLineInput = serde_json::from_str(&out).expect("parse echoed json");
    assert_eq!(parsed, input);
}

#[test]
fn run_statusline_command_ignores_broken_pipe_when_child_exits_early() {
    let input = sample_input(format!("/tmp/{}", "a".repeat(128 * 1024)));

    let out = run_statusline_command(
        &[
            "sh".into(),
            "-c".into(),
            "exec <&-; printf 'fast-ok'".into(),
        ],
        &input,
    )
    .expect("broken pipe on stdin should be ignored");
    assert_eq!(out, "fast-ok");
}

#[test]
fn run_statusline_command_rejects_empty_and_failing_commands() {
    let input = sample_input("/tmp");

    assert!(run_statusline_command(&[], &input).is_err());
    assert!(run_statusline_command(&["false".into()], &input).is_err());
}

#[test]
fn build_statusline_omits_transient_status_by_default_and_supports_opt_in() {
    let theme = Theme::default();
    let mut default_app = App::new("gemini-4-hydrogen");

    let idle_text = line_text(&build_statusline(
        &default_app,
        render_ctx(&theme, false),
        80,
    ));
    assert!(idle_text.contains("gemini-4-hydrogen"));
    assert!(idle_text.contains("◐ 0k"));
    assert!(!idle_text.contains("idle"));
    assert!(!idle_text.contains("expanded"));

    default_app.submit_user_message("hi".into(), Vec::new());
    let default_busy = line_text(&build_statusline(
        &default_app,
        render_ctx(&theme, true),
        80,
    ));
    assert!(default_busy.contains("▾ expanded"));
    assert!(!default_busy.contains("thinking"));

    default_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
    });
    let default_tool = line_text(&build_statusline(
        &default_app,
        render_ctx(&theme, false),
        80,
    ));
    assert!(!default_tool.contains("read"));

    let mut app = App::new("gemini-4-hydrogen").with_statusline(StatusLineConfig::with_segments(
        vec![StatusSegment::Model, StatusSegment::Context],
        vec![StatusSegment::Expanded, StatusSegment::Status],
    ));

    app.submit_user_message("hi".into(), Vec::new());
    let thinking_text = line_text(&build_statusline(&app, render_ctx(&theme, true), 80));
    assert!(thinking_text.contains("▾ expanded"));
    assert!(thinking_text.contains("◌ thinking"));

    app.apply_agent_event(AgentEvent::TextDelta("hello".into()));
    let streaming_text = line_text(&build_statusline(&app, render_ctx(&theme, false), 80));
    assert!(streaming_text.contains("▸ streaming"));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
    });
    let tool_text = line_text(&build_statusline(&app, render_ctx(&theme, false), 80));
    assert!(tool_text.contains("› read"));
}

#[test]
fn build_statusline_applies_default_and_custom_context_thresholds() {
    let theme = Theme::default();
    let default_samples = [
        (1_500_u64, "Ctx: 1%", theme.tool.ok),
        (51_000, "Ctx: 51%", theme.tool.running),
        (81_000, "Ctx: 81%", theme.tool.error),
    ];
    let custom_samples = [
        (25_000_u64, "Ctx: 25%", theme.tool.running),
        (45_000, "Ctx: 45%", theme.tool.error),
    ];
    let cases = [
        ("default thresholds", None, default_samples.as_slice()),
        (
            "custom thresholds",
            Some(ContextThresholds {
                warn_pct: 20,
                error_pct: 40,
            }),
            custom_samples.as_slice(),
        ),
    ];

    for (name, thresholds, samples) in cases {
        let mut config = StatusLineConfig::default().with_style(StatusLineStyle::Plain);
        if let Some(custom) = thresholds {
            config = config.with_context_thresholds(custom);
        }
        let mut app = App::new("m")
            .with_context_window(100_000)
            .with_statusline(config);

        for &(input_tokens, expected_label, expected_style) in samples {
            app.apply_agent_event(AgentEvent::TurnUsage(Usage {
                input_tokens,
                output_tokens: 0,
                ..Usage::default()
            }));
            let (label, style) = context_span_text_and_style(&app, &theme);
            assert_eq!(label, expected_label, "{name}, tokens: {input_tokens}");
            assert_eq!(style, expected_style, "{name}, tokens: {input_tokens}");
        }
    }

    // Serde defaults populate 50 / 80 when omitted
    let parsed: StatusLineConfig = toml::from_str("").expect("deserialize empty config");
    assert_eq!(parsed.context_thresholds, ContextThresholds::default());
}

#[test]
fn build_statusline_uses_latest_turn_context_fill_and_resets_on_compaction() {
    let theme = Theme::default();
    let mut app = App::new("m")
        .with_context_window(100_000)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Plain));

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 40_000,
        output_tokens: 5_000,
        cache_read_tokens: 10_000,
        ..Usage::default()
    }));
    // Latest context fill is input + output + cache_read + cache_write = 55_000 (55%).
    assert_eq!(context_span_text_and_style(&app, &theme).0, "Ctx: 55%");

    // A subsequent smaller turn replaces latest_context_tokens rather than accumulating.
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 19_000,
        output_tokens: 1_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 20_000);
    assert_eq!(app.usage().input_tokens, 59_000);
    assert_eq!(context_span_text_and_style(&app, &theme).0, "Ctx: 20%");

    // Compaction resets latest_context_tokens to 0.
    app.apply_agent_event(AgentEvent::Compacted {
        before_messages: 10,
        after_messages: 3,
        summary_chars: 420,
        trigger: CompactionTrigger::Manual,
    });
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(context_span_text_and_style(&app, &theme).0, "Ctx: 0%");
}

#[test]
fn build_statusline_supports_cached_command_segment_and_full_external_mode() {
    let theme = Theme::default();
    let cmd = vec!["nonexistent-statusline-binary-must-not-spawn".into()];
    let mut app = App::new("m").with_statusline(StatusLineConfig::with_segments(
        vec![StatusSegment::Command(cmd.clone())],
        vec![],
    ));

    // Before async refresh populates the cache, rendering does not spawn the command.
    let uncached_text = line_text(&build_statusline(&app, render_ctx(&theme, false), 80));
    assert_eq!(uncached_text.trim(), "");

    // Once cached, rendering reads the cached first line without spawning a subprocess.
    app.set_command_segment_output(cmd, Some("custom-seg\nsecond-line".into()));
    let text = line_text(&build_statusline(&app, render_ctx(&theme, false), 80));
    assert!(text.contains("custom-seg"));
    assert!(!text.contains("second-line"));

    let mut ext_app =
        App::new("m").with_statusline(StatusLineConfig::with_command(vec!["statusline".into()]));
    ext_app.set_external_statusline(Some("\x1b[1;32mok\x1b[0m plain".into()));
    let ext_line = build_statusline(&ext_app, render_ctx(&theme, false), 80);
    assert_eq!(ext_line.spans.len(), 2);
    assert_eq!(ext_line.spans[0].content.as_ref(), "ok");
    assert_eq!(
        ext_line.spans[0].style,
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    );
    assert_eq!(ext_line.spans[1].content.as_ref(), " plain");
    assert_eq!(ext_line.spans[1].style, Style::default());
}

#[test]
fn build_statusline_parses_ansi_in_command_segments_unless_color_overridden() {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");
    let cmd = vec!["git".into(), "branch".into()];

    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let mut app = App::new("m").with_statusline(
            StatusLineConfig::with_segments(vec![StatusSegment::Command(cmd.clone())], vec![])
                .with_style(style),
        );
        app.set_command_segment_output(
            cmd.clone(),
            Some(concat!("\x1b[32m", "main\x1b[0m ", "\x1b[33m", "*\x1b[0m").into()),
        );
        let line = build_statusline(&app, render_ctx(&theme, false), 60);
        let text = line_text(&line);
        assert!(text.contains("main *"), "style={style:?}, text={text:?}");
        assert!(!text.contains("\x1b["), "style={style:?}, text={text:?}");

        let main_span = line
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "main")
            .expect("ansi main span");
        assert_eq!(main_span.style.fg, Some(Color::Green), "style={style:?}");

        let star_span = line
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "*")
            .expect("ansi star span");
        assert_eq!(star_span.style.fg, Some(Color::Yellow), "style={style:?}");

        if style == StatusLineStyle::Pill {
            assert_eq!(main_span.style.bg, theme.chrome.border.fg);
        } else if style == StatusLineStyle::Powerline {
            assert_eq!(main_span.style.bg, theme.overlay.selected.bg);
        }
    }

    // Explicit fg or bg override strips ANSI SGR and applies the configured color instead.
    let styled_cmd = StatusSegment::Command(cmd.clone()).with_style(SegmentStyle {
        bg: Some("#a6e3a1".into()),
        ..SegmentStyle::default()
    });
    let mut override_app = App::new("m").with_statusline(
        StatusLineConfig::with_segments(vec![styled_cmd], vec![]).with_style(StatusLineStyle::Pill),
    );
    override_app
        .set_command_segment_output(cmd.clone(), Some(concat!("\x1b[31m", "main\x1b[0m").into()));
    let override_line = build_statusline(&override_app, render_ctx(&theme, false), 60);
    let main_span = override_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "main")
        .expect("overridden command span");
    assert_eq!(main_span.style.bg, Some(Color::Rgb(0xa6, 0xe3, 0xa1)));
    assert_eq!(main_span.style.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));

    // ANSI-only whitespace output renders as empty and is omitted.
    let mut empty_app = App::new("m").with_statusline(
        StatusLineConfig::with_segments(vec![StatusSegment::Command(cmd.clone())], vec![])
            .with_style(StatusLineStyle::Pill),
    );
    empty_app.set_command_segment_output(cmd, Some("\x1b[32m   \x1b[0m".into()));
    assert_eq!(
        line_text(&build_statusline(&empty_app, render_ctx(&theme, false), 60)).trim(),
        ""
    );
}

#[test]
fn build_statusline_truncates_ansi_command_segments_and_styles_ellipsis() {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");
    let cmd = vec!["git".into(), "branch".into()];

    // Truncating a multi-span ANSI command segment preserves prefix styling and fits width.
    let mut narrow_app = App::new("m").with_statusline(
        StatusLineConfig::with_segments(vec![StatusSegment::Command(cmd.clone())], vec![])
            .with_style(StatusLineStyle::Plain),
    );
    narrow_app.set_command_segment_output(
        cmd.clone(),
        Some(
            concat!(
                "\x1b[36m",
                "feat/",
                "\x1b[32m",
                "very-long-branch-name\x1b[0m"
            )
            .into(),
        ),
    );
    let narrow_line = build_statusline(&narrow_app, render_ctx(&theme, false), 12);
    assert!(narrow_line.width() <= 12);
    let feat_span = narrow_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "feat/")
        .expect("truncated prefix span");
    assert_eq!(feat_span.style.fg, Some(Color::Cyan));

    // ASCII truncation stops matching once truncated and applies modifier overrides to the ellipsis.
    let ascii_patch = load_builtin_tui_preset("ascii").expect("ascii");
    let ascii_tui = resolve_tui_config(None, None, &ascii_patch);
    let italic_cmd = StatusSegment::Command(cmd.clone()).with_style(SegmentStyle {
        italic: Some(true),
        ..SegmentStyle::default()
    });
    let mut ascii_narrow_app = App::new("m").with_tui_config(ascii_tui).with_statusline(
        StatusLineConfig::with_segments(vec![italic_cmd], vec![])
            .with_style(StatusLineStyle::Plain),
    );
    ascii_narrow_app.set_command_segment_output(
        cmd,
        Some(
            concat!(
                "\x1b[36m",
                "feat/",
                "\x1b[32m",
                "very-long",
                "\x1b[31m",
                ".ext\x1b[0m"
            )
            .into(),
        ),
    );
    let ascii_narrow_line = build_statusline(&ascii_narrow_app, render_ctx(&theme, false), 12);
    let ellipsis_span = ascii_narrow_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "...")
        .expect("truncated ascii ellipsis span");
    assert_eq!(ellipsis_span.style.fg, None);
    assert!(ellipsis_span.style.add_modifier.contains(Modifier::ITALIC));
}

#[test]
fn parse_ansi_line_handles_sgr_colors_modifiers_and_incomplete_sequences() {
    let line = parse_ansi_line(concat!(
        "\x1b[1;2;3;4;31;44m",
        "hi",
        "\x1b[22;23;24;39;49m",
        " mid ",
        "\x1b[38;5;208;48;2;10;20;30m",
        "rgb",
        "\x1b[92;100m",
        "br",
        "\x1b[m",
        " end",
        "\x1b[38;5",
    ));
    assert_eq!(line.spans.len(), 5);
    assert_eq!(line.spans[0].content.as_ref(), "hi");
    assert_eq!(
        line.spans[0].style,
        Style::default()
            .fg(Color::Red)
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD | Modifier::DIM | Modifier::ITALIC | Modifier::UNDERLINED)
    );
    assert_eq!(line.spans[1].content.as_ref(), " mid ");
    assert_eq!(line.spans[1].style, Style::default());
    assert_eq!(line.spans[2].content.as_ref(), "rgb");
    assert_eq!(
        line.spans[2].style,
        Style::default()
            .fg(Color::Indexed(208))
            .bg(Color::Rgb(10, 20, 30))
    );
    assert_eq!(line.spans[3].content.as_ref(), "br");
    assert_eq!(
        line.spans[3].style,
        Style::default().fg(Color::LightGreen).bg(Color::DarkGray)
    );
    assert_eq!(line.spans[4].content.as_ref(), " end");
    assert_eq!(line.spans[4].style, Style::default());
}

#[test]
fn build_statusline_supports_plain_and_powerline_styles() {
    let theme = Theme::default();

    let with_status_cfg = |style| {
        StatusLineConfig::with_segments(
            vec![StatusSegment::Model, StatusSegment::Context],
            vec![StatusSegment::Expanded, StatusSegment::Status],
        )
        .with_style(style)
    };

    // Plain style: 1-cell left+right margin, bold accent model fg with no bg fill.
    let mut plain_app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_statusline(with_status_cfg(StatusLineStyle::Plain));
    plain_app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 25_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    plain_app.submit_user_message("hi".into(), Vec::new());

    let plain_line = build_statusline(&plain_app, render_ctx(&theme, false), 40);
    let plain_text = line_text(&plain_line);
    assert!(plain_text.starts_with(" gemini-4"));
    assert!(plain_text.contains("Ctx: 25%"));
    assert!(plain_text.ends_with("thinking"));
    assert_eq!(plain_line.width(), 39);
    assert_eq!(plain_line.spans[0].content.as_ref(), " ");
    assert_eq!(plain_line.spans[1].style.fg, theme.chrome.border_focused.fg);
    assert_eq!(plain_line.spans[1].style.bg, None);
    assert!(
        plain_line.spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );

    // Powerline style (Unicode): pill backgrounds and powerline chevrons.
    let mut pl_app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_statusline(with_status_cfg(StatusLineStyle::Powerline));
    pl_app.submit_user_message("hi".into(), Vec::new());
    let pl_line = build_statusline(&pl_app, render_ctx(&theme, false), 60);
    let pl_text = line_text(&pl_line);
    assert!(pl_text.contains('\u{e0b0}'));
    assert!(pl_text.contains('\u{e0b2}'));
    assert!(pl_text.contains("gemini-4"));
    assert!(pl_text.contains("thinking"));

    // Powerline contrast: pastel Mocha accent gets dark fg; saturated Latte accent keeps light fg.
    let mocha_model = pl_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "gemini-4")
        .expect("mocha powerline model span");
    assert_eq!(mocha_model.style.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));

    let latte = Theme::by_name("catppuccin-latte").expect("catppuccin-latte theme");
    let latte_pl = build_statusline(&pl_app, render_ctx(&latte, false), 60);
    let latte_model = latte_pl
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "gemini-4")
        .expect("latte powerline model span");
    assert_eq!(latte_model.style.fg, Some(Color::Rgb(0xef, 0xf1, 0xf5)));

    // Powerline style (ASCII fallback): '>' and '<' chevrons.
    let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii");
    let ascii_tui = crate::style::config::resolve_tui_config(None, None, &ascii_patch);
    let mut ascii_app = App::new("gemini-4")
        .with_tui_config(ascii_tui)
        .with_statusline(with_status_cfg(StatusLineStyle::Powerline));
    ascii_app.submit_user_message("hi".into(), Vec::new());
    let ascii_text = line_text(&build_statusline(&ascii_app, render_ctx(&theme, false), 60));
    assert!(ascii_text.contains('>'));
    assert!(ascii_text.contains('<'));
    assert!(!ascii_text.contains('\u{e0b0}'));
    assert!(!ascii_text.contains('\u{e0b2}'));

    // Serde deserialization for statusline styles and default.
    for (raw, expected) in [
        (r#"style = "pill""#, StatusLineStyle::Pill),
        (r#"style = "plain""#, StatusLineStyle::Plain),
        (r#"style = "powerline""#, StatusLineStyle::Powerline),
        ("", StatusLineStyle::Pill),
    ] {
        let parsed: StatusLineConfig = toml::from_str(raw).expect("parse statusline style");
        assert_eq!(parsed.style, expected, "input: {raw:?}");
    }
}

#[test]
fn build_statusline_applies_theme_and_segment_colors_in_plain_and_powerline() {
    let themed = Theme::from_toml(
        r##"
        inherits = "catppuccin-mocha"

        [statusline.model]
        fg = "#fab387"
        bold = false

        [statusline.expanded]
        fg = "#f9e2af"
        italic = true

        [statusline.command]
        fg = "#94e2d5"
        bg = "#1e1e2e"
    "##,
    )
    .expect("theme with statusline overrides");
    let cmd = vec!["git".into(), "branch".into()];

    // Plain: theme [statusline] overrides apply, and per-segment overrides win over theme.
    let mut plain_app = App::new("gemini-4").with_statusline(
        StatusLineConfig::with_segments(
            vec![
                StatusSegment::Model,
                StatusSegment::Command(cmd.clone()).with_style(SegmentStyle {
                    fg: Some("#f38ba8".into()),
                    dim: Some(true),
                    ..SegmentStyle::default()
                }),
            ],
            vec![StatusSegment::Expanded],
        )
        .with_style(StatusLineStyle::Plain),
    );
    plain_app.set_command_segment_output(cmd.clone(), Some("main".into()));
    let plain_line = build_statusline(&plain_app, render_ctx(&themed, true), 80);

    let model_span = plain_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "gemini-4")
        .expect("plain model span");
    assert_eq!(model_span.style.fg, Some(Color::Rgb(0xfa, 0xb3, 0x87)));
    assert!(!model_span.style.add_modifier.contains(Modifier::BOLD));

    let cmd_span = plain_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "main")
        .expect("plain command span");
    assert_eq!(cmd_span.style.fg, Some(Color::Rgb(0xf3, 0x8b, 0xa8)));
    assert_eq!(cmd_span.style.bg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
    assert!(cmd_span.style.add_modifier.contains(Modifier::DIM));

    let expanded_span = plain_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "expanded")
        .expect("plain expanded span");
    assert_eq!(expanded_span.style.fg, Some(Color::Rgb(0xf9, 0xe2, 0xaf)));
    assert!(expanded_span.style.add_modifier.contains(Modifier::ITALIC));

    // Powerline: custom bg updates pill bg, contrast fg when fg omitted, and chevron transitions.
    let base_theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");
    let command_bg = Color::Rgb(0xa6, 0xe3, 0xa1);
    let model_fg = Color::Rgb(0xf3, 0x8b, 0xa8);
    let mut pl_app = App::new("gemini-4").with_statusline(
        StatusLineConfig::with_segments(
            vec![
                StatusSegment::Model.with_style(SegmentStyle {
                    fg: Some("#f38ba8".into()),
                    ..SegmentStyle::default()
                }),
                StatusSegment::Command(cmd.clone()).with_style(SegmentStyle {
                    bg: Some("#a6e3a1".into()),
                    ..SegmentStyle::default()
                }),
            ],
            vec![],
        )
        .with_style(StatusLineStyle::Powerline),
    );
    pl_app.set_command_segment_output(cmd, Some("main".into()));
    let pl_line = build_statusline(&pl_app, render_ctx(&base_theme, false), 80);

    let pl_model = pl_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "gemini-4")
        .expect("powerline model span");
    assert_eq!(pl_model.style.fg, Some(model_fg));
    assert_eq!(pl_model.style.bg, base_theme.overlay.selected.bg);

    let pl_cmd = pl_line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "main")
        .expect("powerline command span");
    assert_eq!(pl_cmd.style.bg, Some(command_bg));
    assert_eq!(pl_cmd.style.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));

    let chevrons: Vec<&ratatui::text::Span<'_>> = pl_line
        .spans
        .iter()
        .filter(|s| s.content.as_ref() == "\u{e0b0}")
        .collect();
    assert_eq!(chevrons.len(), 2);
    assert_eq!(chevrons[0].style.fg, base_theme.overlay.selected.bg);
    assert_eq!(chevrons[0].style.bg, Some(command_bg));
    assert_eq!(chevrons[1].style.fg, Some(command_bg));
    assert_eq!(chevrons[1].style.bg, base_theme.chrome.status_bar.bg);
}

#[test]
fn build_statusline_supports_pill_style_unicode_and_ascii() {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");

    let pill_with_status = || {
        StatusLineConfig::with_segments(
            vec![StatusSegment::Model, StatusSegment::Context],
            vec![StatusSegment::Expanded, StatusSegment::Status],
        )
        .with_style(StatusLineStyle::Pill)
    };

    let mut app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_statusline(pill_with_status());
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 62_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    app.submit_user_message("hi".into(), Vec::new());

    let line = build_statusline(&app, render_ctx(&theme, true), 80);
    let text = line_text(&line);
    assert!(text.starts_with("\u{e0b6}gemini-4\u{e0b4}"));
    assert!(text.contains("\u{e0b6}◕ 62%\u{e0b4}"));
    assert!(text.contains("\u{e0b6}▾ expanded\u{e0b4}"));
    assert!(text.contains("\u{e0b6}◌ thinking\u{e0b4}"));
    assert_eq!(line.width(), 80);

    // Model pill uses overlay.selected bg + fg + BOLD.
    let model_span = line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "gemini-4")
        .expect("model pill span");
    assert_eq!(model_span.style.bg, theme.overlay.selected.bg);
    assert_eq!(model_span.style.fg, theme.overlay.selected.fg);
    assert!(model_span.style.add_modifier.contains(Modifier::BOLD));

    // Context pill (62% >= 50%) uses tool.running fg as bg and overlay.selected.fg as fg.
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "◕ 62%")
        .expect("context pill span");
    assert_eq!(ctx_span.style.bg, theme.tool.running.fg);
    assert_eq!(ctx_span.style.fg, theme.overlay.selected.fg);

    // ASCII fallback: square brackets and no Unicode icons.
    let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii");
    let ascii_tui = crate::style::config::resolve_tui_config(None, None, &ascii_patch);
    let mut ascii_app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_tui_config(ascii_tui)
        .with_statusline(pill_with_status());
    ascii_app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 62_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    ascii_app.submit_user_message("hi".into(), Vec::new());

    let ascii_text = line_text(&build_statusline(&ascii_app, render_ctx(&theme, true), 80));
    assert!(ascii_text.contains("[gemini-4]"));
    assert!(ascii_text.contains("[62%]"));
    assert!(ascii_text.contains("[expanded]"));
    assert!(ascii_text.contains("[thinking]"));
    assert!(!ascii_text.contains('\u{e0b6}'));
    assert!(!ascii_text.contains('\u{e0b4}'));

    for span in &line.spans {
        if matches!(span.content.as_ref(), "\u{e0b6}" | "\u{e0b4}")
            || span.content.trim().is_empty()
        {
            assert_eq!(
                span.style.bg, None,
                "pill track/cap span `{}`",
                span.content
            );
        }
    }
}

#[test]
fn build_statusline_applies_theme_and_segment_colors_in_pill_style() {
    let theme = Theme::from_toml(
        r##"
        inherits = "catppuccin-mocha"

        [statusline.model]
        bg = "#cba6f7"
        bold = false

        [statusline.command]
        bg = "#1e1e2e"
    "##,
    )
    .expect("theme with statusline overrides");
    let branch_cmd = vec!["git".into(), "branch".into()];
    let commit_cmd = vec!["git".into(), "rev-parse".into()];

    let mut app = App::new("gemini-4").with_statusline(
        StatusLineConfig::with_segments(
            vec![
                StatusSegment::Model,
                StatusSegment::Command(branch_cmd.clone()),
                StatusSegment::Command(commit_cmd.clone()).with_style(SegmentStyle {
                    fg: Some("#ffffff".into()),
                    bg: Some("#112233".into()),
                    italic: Some(true),
                    ..SegmentStyle::default()
                }),
            ],
            vec![StatusSegment::Expanded.with_style(SegmentStyle {
                bg: Some("#a6e3a1".into()),
                ..SegmentStyle::default()
            })],
        )
        .with_style(StatusLineStyle::Pill),
    );
    app.set_command_segment_output(branch_cmd, Some("main".into()));
    app.set_command_segment_output(commit_cmd, Some("abc1234".into()));

    let line = build_statusline(&app, render_ctx(&theme, true), 100);

    // Theme [statusline.model]: light bg gets dark contrast fg, bold=false removes BOLD, cap matches bg.
    let model_idx = line
        .spans
        .iter()
        .position(|s| s.content.as_ref() == "gemini-4")
        .expect("pill model span");
    let model_bg = Color::Rgb(0xcb, 0xa6, 0xf7);
    assert_eq!(line.spans[model_idx].style.bg, Some(model_bg));
    assert_eq!(
        line.spans[model_idx].style.fg,
        Some(Color::Rgb(0x1e, 0x1e, 0x2e))
    );
    assert!(
        !line.spans[model_idx]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    assert_eq!(line.spans[model_idx - 1].content.as_ref(), "\u{e0b6}");
    assert_eq!(line.spans[model_idx - 1].style.fg, Some(model_bg));
    assert_eq!(line.spans[model_idx + 1].content.as_ref(), "\u{e0b4}");
    assert_eq!(line.spans[model_idx + 1].style.fg, Some(model_bg));

    // Theme [statusline.command]: dark bg gets light contrast fg.
    let branch_span = line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "main")
        .expect("pill theme command span");
    assert_eq!(branch_span.style.bg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
    assert_eq!(branch_span.style.fg, Some(Color::Rgb(0xef, 0xf1, 0xf5)));

    // Per-segment override wins over theme [statusline.command] and preserves explicit fg + italic.
    let commit_span = line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "abc1234")
        .expect("pill overridden command span");
    assert_eq!(commit_span.style.bg, Some(Color::Rgb(0x11, 0x22, 0x33)));
    assert_eq!(commit_span.style.fg, Some(Color::Rgb(0xff, 0xff, 0xff)));
    assert!(commit_span.style.add_modifier.contains(Modifier::ITALIC));

    // Per-segment bg-only override on built-in expanded segment picks dark contrast fg.
    let expanded_span = line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "▾ expanded")
        .expect("pill expanded span");
    assert_eq!(expanded_span.style.bg, Some(Color::Rgb(0xa6, 0xe3, 0xa1)));
    assert_eq!(expanded_span.style.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
}

#[test]
fn render_statusline_uses_transparent_track_only_for_pill_style() {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");
    let expected_fg = theme.chrome.status_bar.fg.expect("mocha status_bar fg");
    let expected_bar_bg = theme.chrome.status_bar.bg.expect("mocha status_bar bg");

    let pill_app = App::new("m")
        .with_context_window(100_000)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Pill));
    let pill_buf = render_statusline_buf(&pill_app, &theme, 40);
    assert_eq!(pill_buf[(0, 0)].symbol(), "\u{e0b6}");
    assert_eq!(pill_buf[(0, 0)].bg, Color::Reset);
    assert_eq!(pill_buf[(39, 0)].bg, Color::Reset);
    assert_eq!(pill_buf[(39, 0)].fg, expected_fg);

    for style in [StatusLineStyle::Plain, StatusLineStyle::Powerline] {
        let app = App::new("m")
            .with_context_window(100_000)
            .with_statusline(StatusLineConfig::default().with_style(style));
        let buf = render_statusline_buf(&app, &theme, 40);
        assert_eq!(
            buf[(39, 0)].bg,
            expected_bar_bg,
            "trailing track cell for {style:?}"
        );
    }

    let mut ext_app = App::new("m").with_statusline(
        StatusLineConfig::with_command(vec!["statusline".into()]).with_style(StatusLineStyle::Pill),
    );
    ext_app.set_external_statusline(Some("ext".into()));
    let ext_buf = render_statusline_buf(&ext_app, &theme, 40);
    assert_eq!(ext_buf[(39, 0)].bg, expected_bar_bg);
}

#[test]
fn pill_context_usage_icon_progresses_across_unicode_and_nerd_thresholds() {
    let theme = Theme::default();
    let nerd_patch = load_builtin_tui_preset("nerd").expect("nerd");
    let nerd_tui = resolve_tui_config(None, None, &nerd_patch);
    assert!(nerd_tui.glyphs.is_nerd());
    assert!(!TuiGlyphsConfig::default().is_nerd());

    let suites = [
        (
            "unicode",
            TuiConfig::default(),
            [
                (0_u64, "○ 0%"),
                (11_000, "○ 11%"),
                (12_000, "◔ 12%"),
                (36_000, "◔ 36%"),
                (37_000, "◑ 37%"),
                (61_000, "◑ 61%"),
                (62_000, "◕ 62%"),
                (86_000, "◕ 86%"),
                (87_000, "● 87%"),
                (100_000, "● 100%"),
            ]
            .as_slice(),
        ),
        (
            "nerd",
            nerd_tui,
            [
                (0_u64, "\u{f0130} 0%"),
                (5_000, "\u{f0130} 5%"),
                (6_000, "\u{f0a9e} 6%"),
                (19_000, "\u{f0a9f} 19%"),
                (31_000, "\u{f0aa0} 31%"),
                (44_000, "\u{f0aa1} 44%"),
                (56_000, "\u{f0aa2} 56%"),
                (69_000, "\u{f0aa3} 69%"),
                (81_000, "\u{f0aa4} 81%"),
                (94_000, "\u{f0aa5} 94%"),
                (100_000, "\u{f0aa5} 100%"),
            ]
            .as_slice(),
        ),
    ];

    for (name, tui_config, samples) in suites {
        for &(used, expected) in samples {
            let mut app = App::new("gemini-4")
                .with_context_window(100_000)
                .with_tui_config(tui_config.clone())
                .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Pill));
            app.apply_agent_event(AgentEvent::TurnUsage(Usage {
                input_tokens: used,
                output_tokens: 0,
                ..Usage::default()
            }));

            let text = line_text(&build_statusline(&app, render_ctx(&theme, false), 80));
            assert!(
                text.contains(&format!("\u{e0b6}{expected}\u{e0b4}")),
                "{name}: expected `{expected}` for {used} tokens, got `{text}`"
            );
        }
    }
}

#[test]
fn parse_ansi_line_handles_empty_and_multiline_inputs() {
    assert_eq!(line_text(&parse_ansi_line("")), "");

    let multi = parse_ansi_line(concat!("\x1b[32m", "first\nsecond"));
    assert_eq!(multi.spans.len(), 1);
    assert_eq!(multi.spans[0].content.as_ref(), "first");
    assert_eq!(multi.spans[0].style, Style::default().fg(Color::Green));
}

#[test]
fn build_statusline_handles_empty_segments_and_missing_external_output() {
    let theme = Theme::default();

    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let cfg = StatusLineConfig::with_segments(vec![], vec![]).with_style(style);
        let app = App::new("gemini-4-hydrogen").with_statusline(cfg);
        let text = line_text(&build_statusline(&app, render_ctx(&theme, false), 80));
        assert_eq!(text.trim(), "", "empty segments for style {style:?}");
    }

    // External command configured with external_output = None falls back to built-in segments.
    let app = App::new("gemini-4-hydrogen")
        .with_statusline(StatusLineConfig::with_command(vec!["statusline".into()]));
    let fallback_text = line_text(&build_statusline(&app, render_ctx(&theme, false), 80));
    assert!(fallback_text.contains("gemini-4-hydrogen"));
    assert!(fallback_text.contains("◐ 0k"));
}

#[test]
fn build_statusline_fits_narrow_widths_across_all_styles() {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");
    let widths = [0_u16, 1, 5, 20, 40, 50, 60, 80, 100];

    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::Model, StatusSegment::Context],
            vec![StatusSegment::Expanded, StatusSegment::Status],
        )
        .with_style(style);
        let mut app = App::new("claude-sonnet-4-5-20250929")
            .with_context_window(100_000)
            .with_statusline(cfg);
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 62_000,
            output_tokens: 0,
            ..Usage::default()
        }));
        app.submit_user_message("hi".into(), Vec::new());

        for width in widths {
            let line = build_statusline(&app, render_ctx(&theme, true), width);
            let text = line_text(&line);

            assert!(
                line.width() <= usize::from(width),
                "style={style:?}, width={width}, actual_width={}, text={text:?}",
                line.width()
            );

            if style == StatusLineStyle::Pill {
                let open_caps = text.matches('\u{e0b6}').count();
                let close_caps = text.matches('\u{e0b4}').count();
                assert_eq!(
                    open_caps, close_caps,
                    "balanced pill caps at width={width}: {text:?}"
                );
            }

            if width >= 80 {
                assert!(text.contains("claude-sonnet-4-5-20250929"), "width={width}");
                assert!(text.contains("62%"), "width={width}");
                assert!(text.contains("expanded"), "width={width}");
                assert!(text.contains("thinking"), "width={width}");
            } else if width == 20 {
                assert!(
                    text.contains('…'),
                    "expected truncated model at width=20 for {style:?}, got {text:?}"
                );
            }
        }
    }
}

#[test]
fn build_statusline_right_only_and_reclaimed_width_fit_narrow_bounds() {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");

    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let cfg = StatusLineConfig::with_segments(
            vec![],
            vec![StatusSegment::Expanded, StatusSegment::Status],
        )
        .with_style(style);
        let mut app = App::new("gemini-4-hydrogen").with_statusline(cfg);
        app.submit_user_message("hi".into(), Vec::new());

        for width in [0_u16, 1, 5, 10, 14, 20, 40] {
            let line = build_statusline(&app, render_ctx(&theme, true), width);
            assert!(
                line.width() <= usize::from(width),
                "right-only style={style:?}, width={width}, actual_width={}, text={:?}",
                line.width(),
                line_text(&line)
            );
        }
    }

    let mut reclaimed_app = App::new("claude-sonnet-4-5-20250929")
        .with_context_window(100_000)
        .with_statusline(StatusLineConfig::with_segments(
            vec![StatusSegment::Model, StatusSegment::Context],
            vec![],
        ));
    reclaimed_app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 62_000,
        output_tokens: 0,
        ..Usage::default()
    }));

    let line = build_statusline(&reclaimed_app, render_ctx(&theme, false), 12);
    let text = line_text(&line);
    assert!(line.width() <= 12, "width=12, text={text:?}");
    assert!(
        text.contains("claude-so…"),
        "expected dropped Context width to be reclaimed by Model, got {text:?}"
    );
    assert!(
        !text.contains("62%"),
        "Context should be dropped at width=12"
    );
}

#[test]
fn statusline_input_serializes_claude_code_fields_alongside_native_context() {
    let mut app = App::new("claude-opus-4-6")
        .with_model_display_name("Opus 4.6")
        .with_context_window(1_000_000)
        .with_cwd("/tmp/repo");
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 240_000,
        output_tokens: 10_000,
        ..Usage::default()
    }));

    let json = serde_json::to_value(app.statusline_input()).expect("serialize statusline input");
    assert_eq!(json["cwd"], "/tmp/repo");
    assert_eq!(json["workspace"]["current_dir"], "/tmp/repo");
    assert_eq!(json["model"]["id"], "claude-opus-4-6");
    assert_eq!(json["model"]["display_name"], "Opus 4.6");
    assert_eq!(json["context"]["used_tokens"], 250_000);
    assert_eq!(json["context"]["window_size"], 1_000_000);
    assert_eq!(json["context_window"]["context_window_size"], 1_000_000);
    assert_eq!(
        json["context_window"]["current_usage"]["input_tokens"],
        250_000
    );
    assert_eq!(json["status"], "idle");

    let no_window_app = App::new("claude-opus-4-6").with_cwd("/tmp/repo");
    let no_window_json =
        serde_json::to_value(no_window_app.statusline_input()).expect("serialize without window");
    assert_eq!(no_window_json["model"]["display_name"], "claude-opus-4-6");
    assert!(no_window_json.get("context_window").is_none());

    let empty_display_ctx = StatusContext {
        model: "m",
        model_display: "",
        cwd: Some("/tmp"),
        used_tokens: 0,
        context_window: None,
        status: &AppStatus::Idle,
        expanded: false,
        width: 80,
        separator: " | ",
        ascii: false,
        nerd: false,
        external_output: None,
        command_outputs: &std::collections::BTreeMap::new(),
    };
    let empty_display_json =
        serde_json::to_value(empty_display_ctx.to_input()).expect("serialize empty display");
    assert!(empty_display_json["model"].get("display_name").is_none());
}

#[test]
fn parse_ansi_lines_and_render_statusline_support_multiline_external_output() {
    let theme = Theme::default();
    let parsed = parse_ansi_lines(concat!(
        "\x1b[32m",
        "line-1\x1b[0m\n",
        "\x1b[1;34m",
        "line-2\x1b[0m\nline-3\nline-4\nline-5\n\n",
    ));
    assert_eq!(parsed.len(), MAX_EXTERNAL_STATUSLINE_LINES);
    assert_eq!(line_text(&parsed[0]), "line-1");
    assert_eq!(parsed[0].spans[0].style, Style::default().fg(Color::Green));
    assert_eq!(line_text(&parsed[1]), "line-2");
    assert_eq!(
        parsed[1].spans[0].style,
        Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD)
    );
    assert_eq!(line_text(&parsed[2]), "line-3");
    assert_eq!(line_text(&parsed[3]), "line-4");

    let trailing_trimmed = parse_ansi_lines("first\nsecond\n\n");
    assert_eq!(trailing_trimmed.len(), 2);
    assert_eq!(line_text(&trailing_trimmed[0]), "first");
    assert_eq!(line_text(&trailing_trimmed[1]), "second");

    // Truncating at MAX_EXTERNAL_STATUSLINE_LINES must also drop a newly exposed trailing blank line.
    let truncated_blank = parse_ansi_lines("a\nb\nc\n\ne");
    assert_eq!(truncated_blank.len(), 3);
    assert_eq!(line_text(&truncated_blank[0]), "a");
    assert_eq!(line_text(&truncated_blank[1]), "b");
    assert_eq!(line_text(&truncated_blank[2]), "c");

    let mut ext_app =
        App::new("m").with_statusline(StatusLineConfig::with_command(vec!["statusline".into()]));
    ext_app.set_external_statusline(Some(
        concat!("\x1b[32m", "top\x1b[0m\n", "\x1b[33m", "bot\x1b[0m\n\n").into(),
    ));
    assert_eq!(statusline_height(&ext_app), 2);
    let lines = build_statusline_lines(&ext_app, render_ctx(&theme, false), 40);
    assert_eq!(lines.len(), 2);
    assert_eq!(line_text(&lines[0]), "top");
    assert_eq!(line_text(&lines[1]), "bot");

    let mut term = Terminal::new(TestBackend::new(20, 2)).expect("test terminal");
    _ = term
        .draw(|frame| {
            render_statusline(
                &ext_app,
                render_ctx(&theme, false),
                frame,
                Rect::new(0, 0, 20, 2),
            );
        })
        .expect("draw multiline external statusline");
    let buf = term.backend().buffer();
    let row0: String = (0..3).map(|x| buf[(x, 0)].symbol()).collect();
    let row1: String = (0..3).map(|x| buf[(x, 1)].symbol()).collect();
    assert_eq!(row0, "top");
    assert_eq!(row1, "bot");

    // Empty external output still reserves 1 row and renders a single empty line.
    ext_app.set_external_statusline(Some(String::new()));
    assert_eq!(statusline_height(&ext_app), 1);
    assert_eq!(
        build_statusline_lines(&ext_app, render_ctx(&theme, false), 40).len(),
        1
    );

    // Built-in styles always stay at height 1 even if stale external output is present.
    let mut builtin_app = App::new("m");
    builtin_app.set_external_statusline(Some("a\nb\nc".into()));
    assert_eq!(statusline_height(&builtin_app), 1);
}
