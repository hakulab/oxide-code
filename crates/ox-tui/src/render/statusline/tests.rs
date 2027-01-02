use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use ox_core::agent::AgentEvent;
use ox_core::catalog::ModelPricing;
use ox_core::client::{ReasoningEffort, Usage};
use ox_core::compaction::CompactionTrigger;
use ox_core::message::Message;
use ox_core::plugin::{PluginCommand, PluginManifest};
use ox_core::subagent::TeammateState;
use ox_core::test_support::{ScriptedPlugin, TEST_MODEL};
use ox_protocol::plugin::SessionMode;
use ox_protocol::tui::GlyphsInput;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{Value, json};

use super::{
    ContextInput, HitRegionAction, MAX_EXTERNAL_STATUSLINE_LINES, MAX_HIT_REGIONS, ModelInput,
    RenderedStatusline, StatusLineConfig, StatusLineInput, StatusLineOutput, StatuslineHitRegion,
    SurfaceHitRegion, ThemeInput, TranscriptViewHintsInput, parse_ansi_lines,
    parse_single_ansi_line, parse_statusline_regions, render_statusline,
    render_statusline_with_hits, run_statusline_command, statusline_height, theme_input_from_theme,
};
use crate::app::PluginLoadKind;
use crate::input::keymap::{CommandId, KeySequence, Keymap};
use crate::render::hit_map::{HitMap, HitTarget, SurfaceSlashCommand};
use crate::render::plugin_render::theme_style_from_style;
use crate::style::config::{load_builtin_tui_preset, resolve_tui_config};
use crate::style::theme::Theme;
use crate::test_support::{line_text, spawn_subagent_event, test_app};

#[test]
fn statusline_input_from_app_captures_state_theme_glyphs_and_options() {
    let nerd = load_builtin_tui_preset("nerd").expect("nerd preset");
    let tui_config =
        resolve_tui_config(None, Some(&nerd), &toml::Table::new()).expect("resolve nerd preset");
    let cfg: StatusLineConfig = toml::from_str(indoc! {r#"
        style = "powerline"
        left = ["model", "context"]
    "#})
    .expect("parse statusline config");

    let mut app = test_app()
        .with_model_display_name("Test Model")
        .with_cwd("/tmp/repo")
        .with_context_window(200_000)
        .with_theme(Theme::by_name("catppuccin-mocha").expect("mocha theme"))
        .with_tui_config(tui_config)
        .with_statusline(cfg);
    app.set_expanded(true);
    _ = app.submit_user_message("hi".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 42_000,
        ..Usage::default()
    }));

    let input = app.statusline_input(104);
    assert_eq!(input.cwd, "/tmp/repo");
    assert_eq!(input.model.id, TEST_MODEL);
    assert_eq!(input.model.display_name.as_deref(), Some("Test Model"));
    assert_eq!(input.context.used_tokens, 42_000);
    assert_eq!(input.context.window_size, Some(200_000));
    assert_eq!(input.status, "thinking");
    assert_eq!(input.width, 104);
    assert!(input.expanded);
    assert!(input.glyphs.nerd);
    assert!(!input.glyphs.ascii);
    assert_eq!(
        input
            .theme
            .status_bar
            .as_ref()
            .and_then(|s| s.bg.as_deref()),
        Some("#313244")
    );
    assert_eq!(
        input.theme.success.as_ref().and_then(|s| s.fg.as_deref()),
        Some("#a6e3a1")
    );
    assert_eq!(
        input.theme.success.as_ref().and_then(|s| s.bg.as_deref()),
        None
    );
    assert_eq!(input.config["style"], json!("powerline"));
    assert_eq!(input.config["left"], json!(["model", "context"]));
}

#[test]
fn theme_input_formats_ansi_colors_and_modifiers() {
    let ansi = Theme::by_name("ansi").expect("ansi theme");
    let wire = theme_input_from_theme(&ansi);
    assert_eq!(
        wire.border.as_ref().and_then(|s| s.dim),
        Some(true),
        "ansi border should preserve DIM modifier"
    );
    assert_eq!(
        wire.tool_error.as_ref().and_then(|s| s.fg.as_deref()),
        Some("red")
    );
    assert_eq!(
        wire.success.as_ref().and_then(|s| s.fg.as_deref()),
        Some("green")
    );
    assert_eq!(wire.success.as_ref().and_then(|s| s.bg.as_deref()), None);

    let mut fallback_theme = Theme::by_name("catppuccin-mocha").expect("mocha theme");
    fallback_theme.diff.added.fg = None;
    fallback_theme.code.string = Style::default().fg(Color::Rgb(0x40, 0xa0, 0x2b));
    let fallback_wire = theme_input_from_theme(&fallback_theme);
    assert_eq!(
        fallback_wire.success.as_ref().and_then(|s| s.fg.as_deref()),
        Some("#40a02b")
    );
    assert_eq!(
        fallback_wire.success.as_ref().and_then(|s| s.bg.as_deref()),
        None
    );
}

#[tokio::test]
async fn run_statusline_command_passes_json_and_reads_stdout() {
    let input = StatusLineInput {
        cwd: "/tmp/repo".into(),
        model: ModelInput {
            id: TEST_MODEL.into(),
            display_name: Some("Test Model".into()),
        },
        reasoning_effort: Some("high".into()),
        context: ContextInput {
            used_tokens: 12_000,
            window_size: Some(200_000),
        },
        cost_usd: Some(0.0125),
        today_cost_usd: None,
        output_tokens_per_sec: Some(48.0),
        status: "idle".into(),
        session_mode: Some(SessionMode::Auto),
        active_tasks: Some(1),
        width: 100,
        expanded: true,
        transcript_view: None,
        view_hints: None,
        theme: theme_input_from_theme(&Theme::default()),
        glyphs: GlyphsInput {
            ascii: false,
            nerd: true,
            status_separator: " · ".into(),
        },
        config: json!({ "style": "pill" }),
    };

    let out = run_statusline_command(&["cat".into()], &input, Duration::from_secs(5))
        .await
        .expect("run cat");
    let parsed: StatusLineInput = serde_json::from_str(&out).expect("parse echoed json");
    assert_eq!(parsed, input);
}

#[tokio::test]
async fn run_statusline_command_ignores_broken_pipe_and_reports_errors() {
    let input = sample_input(format!("/tmp/{}", "a".repeat(128 * 1024)));
    let out = run_statusline_command(
        &["printf".into(), "ok".into()],
        &input,
        Duration::from_secs(5),
    )
    .await
    .expect("early exit should ignore broken pipe");
    assert_eq!(out, "ok");

    assert!(
        run_statusline_command(&[], &input, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(
        run_statusline_command(&["false".into()], &input, Duration::from_secs(5))
            .await
            .is_err()
    );
    assert!(
        run_statusline_command(
            &["__ox_nonexistent_statusline_binary__".into()],
            &input,
            Duration::from_secs(5),
        )
        .await
        .is_err()
    );
}

#[test]
fn parse_ansi_lines_parses_sgr_and_caps_line_count() {
    assert_eq!(parse_ansi_lines([""]), Vec::<Line<'static>>::new());

    let single = parse_single_ansi_line(concat!("\x1b[32m", "first"));
    assert_eq!(single.spans.len(), 1);
    assert_eq!(single.spans[0].content.as_ref(), "first");
    assert_eq!(single.spans[0].style, Style::default().fg(Color::Green));

    let styled = parse_single_ansi_line(concat!(
        "\x1b[1;38;2;203;166;247;48;2;30;30;46m",
        "hello\x1b[0m"
    ));
    assert_eq!(line_text(&styled), "hello");
    assert_eq!(styled.spans[0].style.fg, Some(Color::Rgb(203, 166, 247)));
    assert_eq!(styled.spans[0].style.bg, Some(Color::Rgb(30, 30, 46)));
    assert!(styled.spans[0].style.add_modifier.contains(Modifier::BOLD));

    let capped = parse_ansi_lines("l1\nl2\nl3\nl4\nl5\n\n".lines());
    assert_eq!(capped.len(), MAX_EXTERNAL_STATUSLINE_LINES);
    assert_eq!(line_text(&capped[3]), "l4");

    let sliced = parse_ansi_lines(&["a".to_owned(), "b".to_owned(), String::new()]);
    assert_eq!(sliced.len(), 2);
}

#[test]
fn statusline_height_and_render_respect_enabled_flag_and_cached_lines() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    assert_eq!(statusline_height(&app), 0);

    app.set_statusline_lines(vec![Line::from(Span::styled(
        "cached-bar",
        Style::default().fg(Color::Cyan),
    ))]);
    assert_eq!(statusline_height(&app), 1);

    let mut term = Terminal::new(TestBackend::new(20, 1)).expect("test terminal");
    _ = term
        .draw(|frame| render_statusline(&app, frame, Rect::new(0, 0, 20, 1)))
        .expect("draw statusline");
    let buf = term.backend().buffer();
    let row: String = (0..20).map(|x| buf[(x, 0)].symbol()).collect();
    assert!(row.starts_with("cached-bar"));
    assert_eq!(buf[(0, 0)].fg, Color::Cyan);
    assert_eq!(buf[(15, 0)].bg, Color::Reset);

    let mut disabled = test_app().with_statusline(StatusLineConfig::disabled());
    disabled.set_statusline_lines(vec![Line::raw("should-not-render")]);
    assert_eq!(statusline_height(&disabled), 0);

    let mut noop_term = Terminal::new(TestBackend::new(20, 1)).expect("test terminal");
    _ = noop_term
        .draw(|frame| {
            render_statusline(&disabled, frame, Rect::new(0, 0, 20, 1));
            render_statusline(&app, frame, Rect::new(0, 0, 20, 0));
            render_statusline(&test_app(), frame, Rect::new(0, 0, 20, 1));
        })
        .expect("draw noop statuslines");
    let blank: String = (0..20)
        .map(|x| noop_term.backend().buffer()[(x, 0)].symbol())
        .collect();
    assert_eq!(blank.trim(), "");
}

#[test]
fn statusline_input_tracks_streaming_and_tool_statuses_and_formats_theme_colors() {
    let mut app = test_app();
    assert_eq!(app.statusline_input(80).status, "idle");

    _ = app.submit_user_message("run".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("hi".into()));
    assert_eq!(app.statusline_input(80).status, "streaming");

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "bash".into(),
        arguments: json!({ "command": "true" }),
        summary: None,
    });
    assert_eq!(app.statusline_input(80).status, "tool:bash");

    for (color, expected) in [
        (Color::Cyan, Some("cyan")),
        (Color::Rgb(0x12, 0x34, 0x56), Some("#123456")),
        (Color::Indexed(42), Some("42")),
    ] {
        let style =
            theme_style_from_style(Style::default().fg(color).remove_modifier(Modifier::BOLD));
        assert_eq!(style.fg.as_deref(), expected, "color {color:?}");
        assert_eq!(style.bold, Some(false), "color {color:?}");
    }
}

#[test]
fn statusline_input_from_app_populates_telemetry_fields() {
    let pricing = ModelPricing {
        input: 3.0,
        output: 15.0,
        cache_read: 0.3,
        cache_write: 0.0,
    };
    let mut app = test_app()
        .with_model_pricing(pricing)
        .with_reasoning_effort(ReasoningEffort::Xhigh);

    let initial = app.statusline_input(100);
    assert_eq!(initial.cost_usd, None);
    assert_eq!(initial.output_tokens_per_sec, None);
    assert_eq!(initial.active_tasks, None);
    assert_eq!(initial.reasoning_effort.as_deref(), Some("xhigh"));

    let ignored_samples = [
        (0, Some(1_000)),
        (100, Some(0)),
        (100, Some(-5)),
        (100, None),
    ];
    for (tokens, duration) in ignored_samples {
        app.record_turn_throughput(tokens, duration);
        assert_eq!(app.output_tokens_per_sec(), None);
    }

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 1_000,
        output_tokens: 200,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 50,
    }));
    app.record_turn_throughput(200, Some(2_000));
    for (tokens, duration) in ignored_samples {
        app.record_turn_throughput(tokens, duration);
        assert_eq!(app.output_tokens_per_sec(), Some(100.0));
    }
    app.apply_team_event(spawn_subagent_event(
        "explorer",
        "rg",
        TeammateState::Running,
    ));

    let updated = app.statusline_input(100);
    assert_eq!(updated.cost_usd, Some(0.006));
    assert_eq!(updated.output_tokens_per_sec, Some(100.0));
    assert_eq!(updated.active_tasks, Some(1));
    assert_eq!(updated.reasoning_effort.as_deref(), Some("xhigh"));
}

#[test]
fn statusline_input_populates_visible_session_mode() {
    let mut app = test_app().with_session_mode(SessionMode::Manual);
    assert_eq!(
        app.statusline_input(80).session_mode,
        Some(SessionMode::Manual)
    );

    app.begin_plugin_load(PluginLoadKind::Startup);
    assert_eq!(app.statusline_input(80).session_mode, None);

    app.set_session_mode_silent(SessionMode::Yolo);
    assert_eq!(
        app.statusline_input(80).session_mode,
        Some(SessionMode::Yolo)
    );

    app.set_session_mode_silent(SessionMode::Manual);
    assert_eq!(app.statusline_input(80).session_mode, None);

    _ = app.finish_plugin_load();
    assert_eq!(
        app.statusline_input(80).session_mode,
        Some(SessionMode::Manual)
    );

    app.begin_plugin_load(PluginLoadKind::Startup);
    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    app.set_session_mode_silent(SessionMode::Manual);
    assert_eq!(
        app.statusline_input(80).session_mode,
        Some(SessionMode::Manual)
    );

    _ = app.finish_plugin_load();
    app.set_session_mode_silent(SessionMode::Plan);
    assert_eq!(
        app.statusline_input(80).session_mode,
        Some(SessionMode::Plan)
    );

    app.set_session_mode_silent(SessionMode::Auto);
    assert_eq!(
        app.statusline_input(80).session_mode,
        Some(SessionMode::Auto)
    );
}

#[test]
fn statusline_input_falls_back_to_estimated_tokens_after_compaction_on_non_empty_history() {
    let mut app = test_app().with_context_window(200_000);

    assert_eq!(
        app.statusline_input(80).context.used_tokens,
        0,
        "empty fresh session should stay at 0 tokens"
    );

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 42_000,
        ..Usage::default()
    }));
    app.apply_agent_event(AgentEvent::Compacted {
        before_messages: 10,
        after_messages: 2,
        summary_chars: 120,
        trigger: CompactionTrigger::Manual,
        messages: vec![
            Message::user(indoc! {"
                <compaction-summary>
                Carried over goal and active tasks.
                </compaction-summary>"
            })
            .with_compaction(ox_core::compaction::CompactionMetadata {
                summary: "Carried over goal and active tasks.".into(),
                ..ox_core::compaction::CompactionMetadata::default()
            }),
            Message::user("Continue implementing the fix."),
        ],
    });

    assert_eq!(app.latest_context_tokens(), 0);
    let snapshot = app.session_context_snapshot();
    assert!(snapshot.compaction_summary_tokens > 0);
    let expected = snapshot.reconcile().used;
    assert!(expected > 0);
    assert_eq!(app.statusline_input(80).context.used_tokens, expected);
}

#[test]
fn parse_statusline_regions_enforces_allowlist_bounds_and_cap() {
    let region = |row, col, width, height, command: &str| SurfaceHitRegion {
        row,
        col,
        width,
        height,
        action: HitRegionAction::SlashCommand {
            command: command.to_owned(),
        },
    };
    let last_valid_row = u16::try_from(MAX_EXTERNAL_STATUSLINE_LINES - 1).expect("fits u16");
    let out_of_bounds_row = u16::try_from(MAX_EXTERNAL_STATUSLINE_LINES).expect("fits u16");

    let parsed = parse_statusline_regions(
        &[
            region(0, 0, 5, 1, "/resume"),
            region(0, 6, 5, 1, "/diff"),
            region(0, 12, 7, 1, "/model"),
            region(0, 20, 6, 1, "/effort"),
            region(0, 27, 7, 1, "/context"),
            region(0, 35, 7, 1, " /stats "),
            region(last_valid_row, 2, 5, 1, "/context"),
            region(0, 0, 5, 1, "/quit"),
            region(0, 0, 5, 1, "/model test-model"),
            region(0, 0, 5, 1, "/effort high"),
            region(0, 0, 5, 1, "/context --extra"),
            region(0, 5, 0, 1, "/context"),
            region(0, 5, 4, 0, "/context"),
            region(out_of_bounds_row, 0, 4, 1, "/context"),
            SurfaceHitRegion {
                row: 0,
                col: 0,
                width: 5,
                height: 1,
                action: HitRegionAction::Reinvoke {
                    args: "30d".to_owned(),
                },
            },
            SurfaceHitRegion {
                row: 0,
                col: 6,
                width: 5,
                height: 1,
                action: HitRegionAction::Inspect {
                    title: Some("Day".to_owned()),
                    content: "detail".to_owned(),
                },
            },
        ],
        MAX_EXTERNAL_STATUSLINE_LINES + 1,
    );
    assert_eq!(
        parsed,
        vec![
            StatuslineHitRegion {
                local_area: Rect::new(0, 0, 5, 1),
                target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Resume),
            },
            StatuslineHitRegion {
                local_area: Rect::new(6, 0, 5, 1),
                target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Diff),
            },
            StatuslineHitRegion {
                local_area: Rect::new(12, 0, 7, 1),
                target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Model),
            },
            StatuslineHitRegion {
                local_area: Rect::new(20, 0, 6, 1),
                target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Effort),
            },
            StatuslineHitRegion {
                local_area: Rect::new(27, 0, 7, 1),
                target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Context),
            },
            StatuslineHitRegion {
                local_area: Rect::new(35, 0, 7, 1),
                target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Stats),
            },
            StatuslineHitRegion {
                local_area: Rect::new(2, last_valid_row, 5, 1),
                target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Context),
            },
        ]
    );

    assert_eq!(
        parse_statusline_regions(&[region(0, 0, 3, 1, "/context")], 0),
        Vec::new()
    );

    let mut invalid_prefix: Vec<_> = (0..MAX_HIT_REGIONS)
        .map(|i| region(0, u16::try_from(i).expect("fits u16"), 1, 1, "/quit"))
        .collect();
    invalid_prefix.push(region(0, 0, 3, 1, "/context"));
    assert_eq!(parse_statusline_regions(&invalid_prefix, 1), Vec::new());

    let oversized: Vec<_> = (0..MAX_HIT_REGIONS + 10)
        .map(|i| region(0, u16::try_from(i).expect("fits u16"), 1, 1, "/context"))
        .collect();
    assert_eq!(
        parse_statusline_regions(&oversized, 1).len(),
        MAX_HIT_REGIONS
    );
}

#[test]
fn render_statusline_with_hits_translates_and_clips_regions_to_area() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    app.set_statusline_output(RenderedStatusline::from_output(&StatusLineOutput {
        lines: vec!["model  21%".to_owned()],
        regions: vec![
            SurfaceHitRegion {
                row: 0,
                col: 7,
                width: 10,
                height: 2,
                action: HitRegionAction::SlashCommand {
                    command: "/context".to_owned(),
                },
            },
            SurfaceHitRegion {
                row: 0,
                col: 25,
                width: 4,
                height: 1,
                action: HitRegionAction::SlashCommand {
                    command: "/context".to_owned(),
                },
            },
        ],
    }));

    let mut hits = HitMap::default();
    let mut term = Terminal::new(TestBackend::new(20, 10)).expect("test terminal");
    _ = term
        .draw(|frame| {
            render_statusline_with_hits(&app, frame, Rect::new(3, 5, 10, 2), &mut hits);
        })
        .expect("draw statusline with hits");

    assert_eq!(hits.hit_test(9, 5), None);
    assert_eq!(
        hits.hit_test(10, 5),
        Some(HitTarget::StatuslineCommand(SurfaceSlashCommand::Context))
    );
    assert_eq!(
        hits.hit_test(12, 5),
        Some(HitTarget::StatuslineCommand(SurfaceSlashCommand::Context))
    );
    assert_eq!(hits.hit_test(13, 5), None);
    assert_eq!(hits.hit_test(10, 6), None);
}

#[test]
fn render_statusline_with_hits_translates_second_row_and_drops_off_row_regions() {
    let output = StatusLineOutput {
        lines: vec!["line-0".to_owned(), "l1  21%".to_owned()],
        regions: vec![
            SurfaceHitRegion {
                row: 1,
                col: 4,
                width: 3,
                height: 1,
                action: HitRegionAction::SlashCommand {
                    command: "/context".to_owned(),
                },
            },
            SurfaceHitRegion {
                row: 2,
                col: 0,
                width: 4,
                height: 1,
                action: HitRegionAction::SlashCommand {
                    command: "/context".to_owned(),
                },
            },
        ],
    };

    let rendered = RenderedStatusline::from_output(&output);
    assert_eq!(
        rendered.regions(),
        &[StatuslineHitRegion {
            local_area: Rect::new(4, 1, 3, 1),
            target: HitTarget::StatuslineCommand(SurfaceSlashCommand::Context),
        }]
    );

    let mut app = test_app().with_statusline(StatusLineConfig::default());
    app.set_statusline_output(rendered);

    let mut hits = HitMap::default();
    let mut term = Terminal::new(TestBackend::new(30, 10)).expect("test terminal");
    _ = term
        .draw(|frame| {
            render_statusline_with_hits(&app, frame, Rect::new(3, 5, 20, 3), &mut hits);
        })
        .expect("draw 2-line statusline with hits");

    assert_eq!(hits.hit_test(7, 5), None);
    assert_eq!(hits.hit_test(6, 6), None);
    assert_eq!(
        hits.hit_test(7, 6),
        Some(HitTarget::StatuslineCommand(SurfaceSlashCommand::Context))
    );
    assert_eq!(
        hits.hit_test(9, 6),
        Some(HitTarget::StatuslineCommand(SurfaceSlashCommand::Context))
    );
    assert_eq!(hits.hit_test(10, 6), None);
    assert_eq!(hits.hit_test(3, 7), None);

    let mut clipped_hits = HitMap::default();
    _ = term
        .draw(|frame| {
            render_statusline_with_hits(&app, frame, Rect::new(3, 5, 20, 1), &mut clipped_hits);
        })
        .expect("draw 2-line statusline clipped to 1 row");
    assert!(clipped_hits.is_empty());
}

#[test]
fn render_statusline_with_hits_suppresses_hits_when_disabled_or_empty() {
    let valid_output = StatusLineOutput {
        lines: vec!["model  21%".to_owned()],
        regions: vec![SurfaceHitRegion {
            row: 0,
            col: 7,
            width: 3,
            height: 1,
            action: HitRegionAction::SlashCommand {
                command: "/context".to_owned(),
            },
        }],
    };
    let mut disabled = test_app().with_statusline(StatusLineConfig::disabled());
    disabled.set_statusline_output(RenderedStatusline::from_output(&valid_output));

    let mut empty_app = test_app();
    let empty_rendered = RenderedStatusline::from_output(&StatusLineOutput {
        lines: vec![String::new()],
        regions: valid_output.regions.clone(),
    });
    assert_eq!(empty_rendered.lines(), []);
    assert_eq!(empty_rendered.regions(), []);
    empty_app.set_statusline_output(empty_rendered);

    let mut active_app = test_app();
    active_app.set_statusline_output(RenderedStatusline::from_output(&valid_output));

    let mut hits = HitMap::default();
    let mut term = Terminal::new(TestBackend::new(20, 2)).expect("test terminal");
    _ = term
        .draw(|frame| {
            render_statusline_with_hits(&disabled, frame, Rect::new(0, 0, 20, 1), &mut hits);
            render_statusline_with_hits(&empty_app, frame, Rect::new(0, 0, 20, 1), &mut hits);
            render_statusline_with_hits(&active_app, frame, Rect::new(0, 0, 0, 1), &mut hits);
            render_statusline_with_hits(&active_app, frame, Rect::new(0, 0, 20, 0), &mut hits);
        })
        .expect("draw suppressed statuslines");

    assert!(hits.is_empty());
}

#[tokio::test]
async fn statusline_stats_region_is_allowlisted_and_click_dispatches_stats_command() {
    let output = StatusLineOutput {
        lines: vec!["model  $0.42".to_owned()],
        regions: vec![
            SurfaceHitRegion {
                row: 0,
                col: 7,
                width: 5,
                height: 1,
                action: HitRegionAction::SlashCommand {
                    command: "/stats".to_owned(),
                },
            },
            SurfaceHitRegion {
                row: 0,
                col: 0,
                width: 5,
                height: 1,
                action: HitRegionAction::SlashCommand {
                    command: "/quit".to_owned(),
                },
            },
        ],
    };

    let rendered = RenderedStatusline::from_output(&output);
    assert_eq!(rendered.regions().len(), 1);
    assert_eq!(
        rendered.regions()[0].target,
        HitTarget::StatuslineCommand(SurfaceSlashCommand::Stats)
    );

    let mut manifest = PluginManifest::new("ox-plugin-stats", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "stats".to_owned(),
        description: "Usage statistics".to_owned(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect scripted stats plugin"),
    );

    let mut app = test_app()
        .with_statusline(StatusLineConfig::default())
        .with_plugins(vec![plugin]);
    app.set_statusline_output(rendered);

    let mut term = Terminal::new(TestBackend::new(40, 10)).expect("test terminal");
    _ = term
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("render frame");

    // Statusline is rendered on the bottom row (row 9), inset by CHROME_LEFT_RAIL (2).
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 10,
        row: 9,
        modifiers: KeyModifiers::NONE,
    };
    let release = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: 10,
        row: 9,
        modifiers: KeyModifiers::NONE,
    };
    _ = app.handle_mouse(click);
    let action = app.handle_mouse(release);
    assert!(
        matches!(
            action,
            Some(crate::app::AppAction::InvokePluginCommand {
                ref plugin,
                ref command,
                ..
            }) if plugin == "ox-plugin-stats" && command == "stats"
        ),
        "expected clicking $0.42 to dispatch /stats, got {action:?}"
    );
}

#[test]
fn statusline_input_populates_compact_view_hints_from_keymap_and_honors_overrides() {
    let default_app = test_app();
    let default_input = default_app.statusline_input(100);
    assert_eq!(
        default_input.view_hints,
        Some(TranscriptViewHintsInput {
            expand: Some("Ctrl+O".to_owned()),
            focus: Some("Alt+O".to_owned()),
        })
    );

    let mut custom_keymap = Keymap::default();
    custom_keymap.unbind_command(CommandId::ToggleExpand);
    custom_keymap.bind(
        "ctrl+x e".parse::<KeySequence>().expect("multi-chord"),
        CommandId::ToggleExpand,
    );
    custom_keymap.bind(
        "f6".parse::<KeySequence>().expect("single chord"),
        CommandId::ToggleExpand,
    );
    custom_keymap.unbind_command(CommandId::ToggleFocus);
    let custom_app = test_app().with_keymap(custom_keymap);
    assert_eq!(
        custom_app.statusline_input(100).view_hints,
        Some(TranscriptViewHintsInput {
            expand: Some("F6".to_owned()),
            focus: None,
        })
    );

    let mut unbound_keymap = Keymap::default();
    unbound_keymap.unbind_command(CommandId::ToggleExpand);
    unbound_keymap.unbind_command(CommandId::ToggleFocus);
    let unbound_app = test_app().with_keymap(unbound_keymap);
    assert_eq!(unbound_app.statusline_input(100).view_hints, None);
}

fn sample_input(cwd: impl Into<String>) -> StatusLineInput {
    StatusLineInput {
        cwd: cwd.into(),
        model: ModelInput {
            id: "m".into(),
            display_name: None,
        },
        reasoning_effort: None,
        context: ContextInput {
            used_tokens: 0,
            window_size: None,
        },
        cost_usd: None,
        today_cost_usd: None,
        output_tokens_per_sec: None,
        status: "idle".into(),
        session_mode: None,
        active_tasks: None,
        width: 80,
        expanded: false,
        transcript_view: None,
        view_hints: None,
        theme: ThemeInput::default(),
        glyphs: GlyphsInput::default(),
        config: Value::Object(serde_json::Map::new()),
    }
}
