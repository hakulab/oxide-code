use ratatui::style::{Color, Modifier, Style};

use ox_core::agent::AgentEvent;
use ox_core::client::Usage;
use ox_core::compaction::CompactionTrigger;

use crate::app::App;
use crate::style::theme::{RenderCtx, Theme};

use super::{
    ContextInput, ContextThresholds, ModelInput, StatusLineConfig, StatusLineInput,
    StatusLineStyle, StatusSegment, WorkspaceInput, build_statusline, parse_ansi_line,
    run_statusline_command,
};

fn render_ctx(theme: &Theme, expanded: bool) -> RenderCtx<'_> {
    RenderCtx {
        width: 80,
        theme,
        expanded,
    }
}

#[test]
fn default_config_uses_model_context_and_busy_status_segments() {
    let cfg = StatusLineConfig::default();
    assert_eq!(cfg.command, None);
    assert_eq!(cfg.style, StatusLineStyle::Pill);
    assert_eq!(cfg.left, vec![StatusSegment::Model, StatusSegment::Context]);
    assert_eq!(
        cfg.right,
        vec![StatusSegment::Expanded, StatusSegment::Status]
    );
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
        },
        context: ContextInput {
            used_tokens: 12_000,
            window_size: Some(200_000),
        },
        status: "idle".into(),
    };

    let out = run_statusline_command(&["cat".into()], &input).expect("run cat");
    let parsed: StatusLineInput = serde_json::from_str(&out).expect("parse echoed json");
    assert_eq!(parsed, input);
}

#[test]
fn run_statusline_command_ignores_broken_pipe_when_child_exits_early() {
    let input = StatusLineInput {
        cwd: format!("/tmp/{}", "a".repeat(128 * 1024)),
        workspace: WorkspaceInput {
            current_dir: "/tmp".into(),
        },
        model: ModelInput { id: "m".into() },
        context: ContextInput {
            used_tokens: 0,
            window_size: None,
        },
        status: "idle".into(),
    };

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
    let input = StatusLineInput {
        cwd: "/tmp".into(),
        workspace: WorkspaceInput {
            current_dir: "/tmp".into(),
        },
        model: ModelInput { id: "m".into() },
        context: ContextInput {
            used_tokens: 0,
            window_size: None,
        },
        status: "idle".into(),
    };

    assert!(run_statusline_command(&[], &input).is_err());
    assert!(run_statusline_command(&["false".into()], &input).is_err());
}

#[test]
fn build_statusline_renders_minimal_idle_and_busy_states() {
    let theme = Theme::default();
    let mut app = App::new("gemini-4-hydrogen");

    let idle_line = build_statusline(&app, render_ctx(&theme, false), 80);
    let idle_text: String = idle_line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(idle_text.contains("◆ gemini-4-hydrogen"));
    assert!(idle_text.contains("◐ 0k"));
    assert!(!idle_text.contains("idle"));
    assert!(!idle_text.contains("expanded"));

    app.submit_user_message("hi".into(), Vec::new());
    let thinking_line = build_statusline(&app, render_ctx(&theme, true), 80);
    let thinking_text: String = thinking_line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(thinking_text.contains("▾ expanded"));
    assert!(thinking_text.contains("◌ thinking"));

    app.apply_agent_event(AgentEvent::TextDelta("hello".into()));
    let streaming_line = build_statusline(&app, render_ctx(&theme, false), 80);
    let streaming_text: String = streaming_line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(streaming_text.contains("▸ streaming"));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
    });
    let tool_line = build_statusline(&app, render_ctx(&theme, false), 80);
    let tool_text: String = tool_line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(tool_text.contains("› read"));
}

#[test]
fn build_statusline_applies_context_three_tier_thresholds() {
    let theme = Theme::default();

    // < 50%: ok
    let mut app = App::new("m")
        .with_context_window(100_000)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Plain));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 1_500,
        output_tokens: 0,
        ..Usage::default()
    }));
    let line = build_statusline(&app, render_ctx(&theme, false), 80);
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(ctx_span.content.as_ref(), "Ctx: 1%");
    assert_eq!(ctx_span.style, theme.tool.ok);

    // >= 50%: warning
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 51_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    let line = build_statusline(&app, render_ctx(&theme, false), 80);
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(ctx_span.content.as_ref(), "Ctx: 51%");
    assert_eq!(ctx_span.style, theme.tool.running);

    // >= 80%: error
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 81_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    let line = build_statusline(&app, render_ctx(&theme, false), 80);
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(ctx_span.content.as_ref(), "Ctx: 81%");
    assert_eq!(ctx_span.style, theme.tool.error);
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
    let line = build_statusline(&app, render_ctx(&theme, false), 80);
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(ctx_span.content.as_ref(), "Ctx: 55%");

    // A subsequent smaller turn replaces latest_context_tokens rather than accumulating.
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 19_000,
        output_tokens: 1_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 20_000);
    assert_eq!(app.usage().input_tokens, 59_000);
    let line = build_statusline(&app, render_ctx(&theme, false), 80);
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(ctx_span.content.as_ref(), "Ctx: 20%");

    // Compaction resets latest_context_tokens to 0.
    app.apply_agent_event(AgentEvent::Compacted {
        before_messages: 10,
        after_messages: 3,
        summary_chars: 420,
        trigger: CompactionTrigger::Manual,
    });
    assert_eq!(app.latest_context_tokens(), 0);
    let line = build_statusline(&app, render_ctx(&theme, false), 80);
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(ctx_span.content.as_ref(), "Ctx: 0%");
}

#[test]
fn build_statusline_respects_custom_context_thresholds() {
    let theme = Theme::default();
    let config = StatusLineConfig::default()
        .with_style(StatusLineStyle::Plain)
        .with_context_thresholds(ContextThresholds {
            warn_pct: 20,
            error_pct: 40,
        });
    let mut app = App::new("m")
        .with_context_window(100_000)
        .with_statusline(config);

    // 25% triggers warning under custom thresholds
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 25_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    let warn_line = build_statusline(&app, render_ctx(&theme, false), 80);
    let warn_span = warn_line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(warn_span.content.as_ref(), "Ctx: 25%");
    assert_eq!(warn_span.style, theme.tool.running);

    // 45% triggers error under custom thresholds
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 45_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    let err_line = build_statusline(&app, render_ctx(&theme, false), 80);
    let err_span = err_line
        .spans
        .iter()
        .find(|s| s.content.starts_with("Ctx:"))
        .expect("context span");
    assert_eq!(err_span.content.as_ref(), "Ctx: 45%");
    assert_eq!(err_span.style, theme.tool.error);

    // Serde defaults populate 50 / 80 when omitted
    let parsed: StatusLineConfig = toml::from_str("").expect("deserialize empty config");
    assert_eq!(parsed.context_thresholds, ContextThresholds::default());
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
    let uncached_line = build_statusline(&app, render_ctx(&theme, false), 80);
    let uncached_text: String = uncached_line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(uncached_text.trim(), "");

    // Once cached, rendering reads the cached first line without spawning a subprocess.
    app.set_command_segment_output(cmd, Some("custom-seg\nsecond-line".into()));
    let line = build_statusline(&app, render_ctx(&theme, false), 80);
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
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
fn build_statusline_supports_compact_and_powerline_styles() {
    let theme = Theme::default();

    // Compact style: no leading space, single-space separator, short context label.
    let mut compact_app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Compact));
    compact_app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 25_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    compact_app.submit_user_message("hi".into(), Vec::new());

    let compact_line = build_statusline(&compact_app, render_ctx(&theme, false), 40);
    let compact_text: String = compact_line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(compact_text.starts_with("gemini-4 25%"));
    assert!(!compact_text.contains("Ctx:"));
    assert!(compact_text.ends_with("thinking"));

    // Powerline style (Unicode): pill backgrounds and powerline chevrons.
    let mut pl_app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Powerline));
    pl_app.submit_user_message("hi".into(), Vec::new());
    let pl_line = build_statusline(&pl_app, render_ctx(&theme, false), 60);
    let pl_text: String = pl_line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(pl_text.contains('\u{e0b0}'));
    assert!(pl_text.contains('\u{e0b2}'));
    assert!(pl_text.contains("gemini-4"));
    assert!(pl_text.contains("thinking"));

    // Powerline style (ASCII fallback): '>' and '<' chevrons.
    let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii");
    let ascii_tui = crate::style::config::resolve_tui_config(None, None, &ascii_patch);
    let mut ascii_app = App::new("gemini-4")
        .with_tui_config(ascii_tui)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Powerline));
    ascii_app.submit_user_message("hi".into(), Vec::new());
    let ascii_line = build_statusline(&ascii_app, render_ctx(&theme, false), 60);
    let ascii_text: String = ascii_line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(ascii_text.contains('>'));
    assert!(ascii_text.contains('<'));
    assert!(!ascii_text.contains('\u{e0b0}'));
    assert!(!ascii_text.contains('\u{e0b2}'));

    // Serde deserialization for all four styles.
    let parsed_pill: StatusLineConfig = toml::from_str(r#"style = "pill""#).expect("parse pill");
    assert_eq!(parsed_pill.style, StatusLineStyle::Pill);
    let parsed_plain: StatusLineConfig = toml::from_str(r#"style = "plain""#).expect("parse plain");
    assert_eq!(parsed_plain.style, StatusLineStyle::Plain);
    let parsed_compact: StatusLineConfig =
        toml::from_str(r#"style = "compact""#).expect("parse compact");
    assert_eq!(parsed_compact.style, StatusLineStyle::Compact);
    let parsed_powerline: StatusLineConfig =
        toml::from_str(r#"style = "powerline""#).expect("parse powerline");
    assert_eq!(parsed_powerline.style, StatusLineStyle::Powerline);
    let parsed_omitted: StatusLineConfig = toml::from_str("").expect("parse default style");
    assert_eq!(parsed_omitted.style, StatusLineStyle::Pill);

    // Narrow widths (width = 5 and width = 0) never panic and keep at least 1-space gap.
    for width in [5_u16, 0_u16] {
        let narrow_compact = build_statusline(&compact_app, render_ctx(&theme, false), width);
        let narrow_compact_text: String = narrow_compact
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(narrow_compact_text.contains("gemini-4"));
        assert!(narrow_compact_text.contains("thinking"));

        let narrow_pl = build_statusline(&pl_app, render_ctx(&theme, false), width);
        let narrow_pl_text: String = narrow_pl.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(narrow_pl_text.contains("gemini-4"));
        assert!(narrow_pl_text.contains("thinking"));
    }
}

#[test]
fn build_statusline_supports_pill_style_unicode_ascii_and_narrow_widths() {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme");

    let mut app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Pill));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 62_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    app.submit_user_message("hi".into(), Vec::new());

    // Unicode mode: rounded pill caps and 1-cell Unicode icons.
    let line = build_statusline(&app, render_ctx(&theme, true), 80);
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(text.contains("\u{e0b6}◆ gemini-4\u{e0b4}"));
    assert!(text.contains("\u{e0b6}◐ 62%\u{e0b4}"));
    assert!(text.contains("\u{e0b6}▾ expanded\u{e0b4}"));
    assert!(text.contains("\u{e0b6}◌ thinking\u{e0b4}"));

    // Model pill uses overlay.selected bg + fg + BOLD.
    let model_span = line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "◆ gemini-4")
        .expect("model pill span");
    assert_eq!(model_span.style.bg, theme.overlay.selected.bg);
    assert_eq!(model_span.style.fg, theme.overlay.selected.fg);
    assert!(model_span.style.add_modifier.contains(Modifier::BOLD));

    // Context pill (62% >= 50%) uses tool.running fg as bg and overlay.selected.fg as fg.
    let ctx_span = line
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "◐ 62%")
        .expect("context pill span");
    assert_eq!(ctx_span.style.bg, theme.tool.running.fg);
    assert_eq!(ctx_span.style.fg, theme.overlay.selected.fg);

    // ASCII fallback: square brackets and no Unicode icons.
    let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii");
    let ascii_tui = crate::style::config::resolve_tui_config(None, None, &ascii_patch);
    let mut ascii_app = App::new("gemini-4")
        .with_context_window(100_000)
        .with_tui_config(ascii_tui)
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Pill));
    ascii_app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 62_000,
        output_tokens: 0,
        ..Usage::default()
    }));
    ascii_app.submit_user_message("hi".into(), Vec::new());

    let ascii_line = build_statusline(&ascii_app, render_ctx(&theme, true), 80);
    let ascii_text: String = ascii_line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(ascii_text.contains("[gemini-4]"));
    assert!(ascii_text.contains("[62%]"));
    assert!(ascii_text.contains("[expanded]"));
    assert!(ascii_text.contains("[thinking]"));
    assert!(!ascii_text.contains('\u{e0b6}'));
    assert!(!ascii_text.contains('\u{e0b4}'));

    // Narrow widths never panic and preserve segments.
    for width in [5_u16, 0_u16] {
        let narrow = build_statusline(&app, render_ctx(&theme, true), width);
        let narrow_text: String = narrow.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(narrow_text.contains("◆ gemini-4"));
        assert!(narrow_text.contains("◌ thinking"));
    }
}

#[test]
fn parse_ansi_line_handles_empty_and_multiline_inputs() {
    let empty = parse_ansi_line("");
    assert_eq!(
        empty
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect::<String>(),
        ""
    );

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
        StatusLineStyle::Compact,
        StatusLineStyle::Powerline,
    ] {
        let cfg = StatusLineConfig::with_segments(vec![], vec![]).with_style(style);
        let app = App::new("gemini-4-hydrogen").with_statusline(cfg);
        let line = build_statusline(&app, render_ctx(&theme, false), 80);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text.trim(), "", "empty segments for style {style:?}");
    }

    // External command configured with external_output = None falls back to built-in segments.
    let app = App::new("gemini-4-hydrogen")
        .with_statusline(StatusLineConfig::with_command(vec!["statusline".into()]));
    let fallback_line = build_statusline(&app, render_ctx(&theme, false), 80);
    let fallback_text: String = fallback_line
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(fallback_text.contains("gemini-4-hydrogen"));
    assert!(fallback_text.contains("◐ 0k"));
}
