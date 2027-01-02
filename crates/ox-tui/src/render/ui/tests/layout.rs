use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use insta::assert_snapshot;
use ox_core::agent::{
    AgentEvent, AgentStopReason, CancellationToken, DetachHandle, SteeringMessage, SteeringMode,
    steering_channel,
};
use ox_core::attachments::attachment_from_bytes;
use ox_core::client::StopReason;
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginLifecycleEvent, PluginManifest};
use ox_core::subagent::TeammateState;
use ox_core::test_support::{ScriptedPlugin, TEST_MODEL};
use ox_protocol::plugin::{PluginServiceState, PluginServiceStatus};
use ratatui::layout::Position;
use ratatui::style::{Color, Modifier};
use unicode_width::UnicodeWidthStr as _;

use super::{
    assert_cell_style, ctrl, key, render_buffer, render_frame, render_frame_with_visible_cursor,
    render_snapshot, render_snapshot_matrix, render_snapshot_with_cursor, render_to_string,
    render_with_cursor, shift, test_app, type_text,
};
use crate::app::{App, PluginLoadKind};
use crate::input::overlay::Overlay;
use crate::notices::{Notice, NoticeAction, NoticeSeverity};
use crate::render::hit_map::HitTarget;
use crate::render::statusline::{StatusLineConfig, parse_ansi_lines};
use crate::style::config::{
    Density, GlyphFrames, InputBorderStyle, LayoutSlot, TaskStripSegment, TuiConfig,
    load_builtin_tui_preset, resolve_tui_config,
};
use crate::style::theme::Theme;
use crate::test_support::{
    buffer_text, find_text, plugin_task_started, row_text, spawn_subagent_event,
};

#[test]
fn render_layout_slot_combinations() {
    type SlotCase<'a> = (&'a str, &'a [LayoutSlot], Option<&'a str>);

    let cases: &[SlotCase<'_>] = &[
        (
            "default",
            &[
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
            ],
            None,
        ),
        (
            "header_no_cwd",
            &[
                LayoutSlot::Header,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
            ],
            None,
        ),
        (
            "header_cwd_and_hints",
            &[
                LayoutSlot::Header,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
                LayoutSlot::Hints,
            ],
            Some("/home/u/src/app"),
        ),
        (
            "top_statusline",
            &[
                LayoutSlot::Statusline,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
            ],
            None,
        ),
        ("empty", &[], None),
        (
            "without_statusline",
            &[LayoutSlot::Transcript, LayoutSlot::Input],
            None,
        ),
        (
            "without_transcript",
            &[LayoutSlot::Input, LayoutSlot::Statusline],
            None,
        ),
    ];

    let mut sections: Vec<(&str, String)> = cases
        .iter()
        .map(|&(name, slots, cwd)| {
            let mut cfg = TuiConfig {
                show_welcome: false,
                ..TuiConfig::default()
            };
            cfg.layout.slots = slots.to_vec();

            let mut app = test_app().with_tui_config(cfg);
            if let Some(dir) = cwd {
                app = app.with_cwd(dir);
            }

            (name, render_snapshot(&app, 90, 14))
        })
        .collect();

    let mut cfg = TuiConfig {
        show_welcome: false,
        ..TuiConfig::default()
    };
    cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Statusline];
    let mut app = test_app().with_tui_config(cfg);
    app.open_overlay(Overlay::confirm("Quit", "Exit now?"));
    sections.push(("overlay_without_input", render_snapshot(&app, 90, 14)));

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_aligns_prompts_and_statusline_on_col_0_and_activity_on_col_2() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    app.set_statusline_lines(parse_ansi_lines(["status-left"]));
    app.submit_user_message("hello world".into(), Vec::new());

    let screen = render_to_string(&app, 80, 12);
    let rows: Vec<&str> = screen.lines().collect();

    let transcript_user_row = rows
        .iter()
        .find(|r| r.contains("hello world"))
        .expect("transcript user row");
    let transcript_prompt_col = transcript_user_row
        .chars()
        .position(|c| c == '❯')
        .expect("transcript prompt glyph");
    assert_eq!(transcript_prompt_col, 0, "transcript ❯ at col 0");

    let activity_row = rows
        .iter()
        .find(|r| r.contains("Thinking..."))
        .expect("activity indicator row");
    let activity_col = activity_row
        .chars()
        .position(|c| c == '⣾')
        .expect("activity spinner glyph");
    assert_eq!(activity_col, 2, "activity spinner at col 2");

    let rule_rows: Vec<&&str> = rows
        .iter()
        .filter(|r| {
            r.trim_end_matches(" MANUAL ").chars().all(|c| c == '─') && r.chars().count() == 80
        })
        .collect();
    assert_eq!(rule_rows.len(), 2, "full-width top/bottom rules");

    let input_row = rows
        .iter()
        .find(|r| r.contains("Working..."))
        .expect("input row");
    let input_prompt_col = input_row
        .chars()
        .position(|c| c == '❯')
        .expect("input prompt glyph");
    assert_eq!(input_prompt_col, 0, "input ❯ at col 0");

    let status_row = rows.last().expect("statusline row");
    assert!(
        status_row.starts_with("status-left"),
        "expected cached statusline aligned flush-left on col 0 on bottom row, got: {status_row:?}"
    );
}

#[test]
fn render_records_transcript_viewport_height() {
    let app = test_app();
    assert_eq!(app.viewport_height(), 0);
    _ = render_to_string(&app, 80, 20);
    // 20 rows minus the 3-row input box and 1-row system status bar.
    assert_eq!(app.viewport_height(), 16);
}

#[test]
fn nerd_preset_renders_nerd_font_tool_glyphs_and_default_separator() {
    let mut app = test_app().with_tui_config(preset_config("nerd"));
    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    app.set_turn_started_at(None);

    assert_snapshot!(render_snapshot(&app, 80, 16));
}

#[test]
fn ascii_preset_renders_only_seven_bit_ascii_characters() {
    let mut app = test_app().with_tui_config(preset_config("ascii"));

    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            # Heading

            - item one
            > quote

            ---

            ```rust
            let x = 1;
            ```

            | A | B |
            | - | - |
            | 1 | 2 |
        "}
        .into(),
    ));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "read".into(),
        arguments: r#"{"path":"a.rs"}"#.into(),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    activate_dynamic_hint(&mut app, "test.ascii", "Use /help for commands");
    let tip_screen = render_to_string(&app, 80, 30);
    assert!(
        tip_screen.contains("[Tip] ") && tip_screen.contains(" | Esc dismiss"),
        "{tip_screen}"
    );
    for (idx, ch) in tip_screen.char_indices() {
        assert!(
            ch.is_ascii(),
            "non-ASCII char {ch:?} (U+{:04X}) at byte {idx} in tip screen:\n{tip_screen}",
            ch as u32
        );
    }

    app.open_overlay(Overlay::confirm("Confirm", "Proceed?"));

    let screen = render_to_string(&app, 80, 30);
    for (idx, ch) in screen.char_indices() {
        assert!(
            ch.is_ascii(),
            "non-ASCII char {ch:?} (U+{:04X}) at byte {idx} in screen:\n{screen}",
            ch as u32
        );
    }
}

#[test]
fn render_input_border_styles_and_cursor_positioning() {
    let cases = [
        ("top_bottom", InputBorderStyle::TopBottom, "❯ ", 2, 12),
        ("rounded", InputBorderStyle::Rounded, "» ", 4, 12),
        ("none", InputBorderStyle::None, "$ ", 2, 13),
    ];

    let sections = cases
        .into_iter()
        .map(|(name, border, prompt, base_x, expected_y)| {
            let mut cfg = TuiConfig {
                show_welcome: false,
                ..TuiConfig::default()
            };
            cfg.input.border = border;
            cfg.input.prompt = prompt.to_owned();

            let mut app = test_app().with_tui_config(cfg);
            app.handle_key(key('a'));
            app.handle_key(shift(KeyCode::Enter));
            type_text(&mut app, "bc");

            let (screen, cursor) = render_snapshot_with_cursor(&app, 60, 14);

            assert_eq!(cursor.x, base_x + 2, "{name}");
            assert_eq!(cursor.y, expected_y, "{name}");
            (name, screen)
        });

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_busy_composer_keeps_cursor_visible_with_dimmed_chrome() {
    let mut app = test_app();
    app.submit_user_message("run checks".into(), Vec::new());
    assert!(app.is_busy());

    let (empty_buf, empty_cursor) = render_frame_with_visible_cursor(&app, 80, 14);
    let empty_screen = buffer_text(&empty_buf);
    let composer_y = u16::try_from(find_row(&empty_screen, "Working...")).expect("row fits u16");

    assert_eq!(empty_cursor, Some(Position::new(2, composer_y)));
    assert_eq!(
        empty_buf[(0, composer_y - 1)].style().fg,
        app.theme().chrome.border.fg,
        "busy composer border should remain dimmed"
    );
    assert_eq!(
        empty_buf[(0, composer_y)].style().fg,
        app.theme().chrome.muted.fg,
        "busy composer prompt should remain dimmed"
    );

    type_text(&mut app, "steer");

    let (typed_buf, typed_cursor) = render_frame_with_visible_cursor(&app, 80, 14);
    let typed_screen = buffer_text(&typed_buf);
    let typed_y = u16::try_from(find_row(&typed_screen, "❯ steer")).expect("row fits u16");

    assert_eq!(typed_cursor, Some(Position::new(7, typed_y)));
    assert_eq!(
        typed_buf[(0, typed_y - 1)].style().fg,
        app.theme().chrome.border.fg,
        "busy composer border should remain dimmed while typing"
    );
}

#[test]
fn render_busy_composer_yields_cursor_to_non_composer_focus() {
    let mut app = test_app();
    app.submit_user_message("run checks".into(), Vec::new());
    type_text(&mut app, "draft");
    app.open_overlay(Overlay::confirm("Quit", "Exit now?"));

    let (_, overlay_cursor) = render_frame_with_visible_cursor(&app, 80, 14);

    assert_eq!(
        overlay_cursor, None,
        "composer must hide cursor while an overlay is open"
    );

    _ = app.handle_key(key(KeyCode::Esc));
    assert!(app.overlay().is_none());
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "checking diff",
        TeammateState::Running,
    ));
    assert!(app.focus_task_strip());

    let (_, task_cursor) = render_frame_with_visible_cursor(&app, 80, 14);

    assert_eq!(
        task_cursor, None,
        "busy main composer must hide cursor while task strip is focused"
    );

    app.open_side_chat(None, "Audit".into(), app.messages().to_vec(), 1);

    let (side_buf, side_cursor) = render_frame_with_visible_cursor(&app, 120, 24);
    let split_x = (0..120u16)
        .find(|&x| side_buf[(x, 0)].symbol() == "╭")
        .expect("side pane top-left border");
    let cursor_x = side_cursor
        .expect("focused side chat must keep cursor visible")
        .x;

    assert!(
        cursor_x >= split_x,
        "busy main composer must not steal cursor from focused side chat ({cursor_x} < {split_x})"
    );

    app.unfocus_side_chat();

    let (returned_buf, returned_cursor) = render_frame_with_visible_cursor(&app, 120, 24);
    let returned_screen = buffer_text(&returned_buf);
    let returned_composer_y =
        u16::try_from(find_row(&returned_screen, "❯ draft")).expect("row fits u16");

    assert_eq!(
        returned_cursor,
        Some(Position::new(7, returned_composer_y)),
        "leaving side chat must return cursor to busy main composer"
    );

    _ = app.open_diff_pane(true);

    let (_, diff_cursor) = render_frame_with_visible_cursor(&app, 120, 24);

    assert_eq!(
        diff_cursor, None,
        "busy main composer must hide cursor while diff pane is focused"
    );
}

#[test]
fn render_uses_configured_prompt_and_hint_separator_for_prompt_style_and_hints() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.prefixes.user = ">> ".into();
    cfg.input.prompt = ">> ".into();
    cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input, LayoutSlot::Hints];

    let mut app = test_app().with_tui_config(cfg);
    app.submit_user_message("line one\nline two".into(), Vec::new());
    app.set_turn_started_at(None);
    activate_dynamic_hint(&mut app, "test.default_sep", "Use /help for commands");

    let default_screen = render_snapshot(&app, 90, 12);

    let mut ascii_cfg = preset_config("ascii");
    ascii_cfg.show_welcome = false;
    ascii_cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input, LayoutSlot::Hints];

    let mut ascii_app = test_app().with_tui_config(ascii_cfg);
    activate_dynamic_hint(&mut ascii_app, "test.ascii_sep", "Use /help for commands");
    let ascii_screen = render_snapshot(&ascii_app, 90, 12);

    assert_snapshot!(render_snapshot_matrix([
        ("default", default_screen),
        ("ascii", ascii_screen),
    ]));
}

#[test]
fn render_input_displays_inline_attachment_token_without_extra_chip_row() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");

    let mut app = test_app();
    let base_height =
        super::super::input::compute_input_height(app.input(), &app.tui_config().input, 80);
    app.handle_paste(png.display().to_string());
    let with_token_height =
        super::super::input::compute_input_height(app.input(), &app.tui_config().input, 80);
    assert_eq!(with_token_height, base_height);

    assert_snapshot!(render_snapshot(&app, 80, 16));
}

#[test]
fn soft_wrapped_single_line_input_grows_height_and_places_cursor() {
    let mut cfg = TuiConfig::default();
    cfg.input.prompt = "> ".to_owned();
    cfg.input.border = InputBorderStyle::TopBottom;
    cfg.input.min_height = 1;
    cfg.input.max_height = 5;
    let mut app = test_app().with_tui_config(cfg);

    type_text(&mut app, "hello world foo");

    let input_h =
        super::super::input::compute_input_height(app.input(), &app.tui_config().input, 12);
    assert_eq!(input_h, 4, "2 wrapped content rows + 2 border rows");

    let (_, cursor) = render_with_cursor(&app, 12, 12);
    assert_eq!(cursor, Position::new(9, 10));

    for _ in 0..7 {
        app.handle_key(key(KeyCode::Left));
    }
    let (_, mid_cursor) = render_with_cursor(&app, 12, 12);
    assert_eq!(mid_cursor, Position::new(2, 10));
}

#[test]
fn render_sizes_statusline_slot_for_multiline_external_command_output() {
    let mut app =
        test_app().with_statusline(StatusLineConfig::with_command(vec!["statusline".into()]));

    app.set_statusline_lines(parse_ansi_lines(
        concat!(
            "\x1b[32m",
            "ext-row-1\x1b[0m\n",
            "\x1b[34m",
            "ext-row-2\x1b[0m\n\n",
        )
        .lines(),
    ));
    let two_rows = render_snapshot(&app, 60, 12);

    app.set_statusline_lines(parse_ansi_lines(
        indoc! {"
            line-1
            line-2
            line-3
            line-4
            line-5

        "}
        .lines(),
    ));
    let capped_four_rows = render_snapshot(&app, 60, 14);

    assert_snapshot!(render_snapshot_matrix([
        ("two_rows", two_rows),
        ("capped_four_rows", capped_four_rows),
    ]));
}

#[test]
fn render_activity_indicator_above_input_when_busy_and_hides_when_idle() {
    let mut app = test_app();
    let idle_screen = render_to_string(&app, 80, 14);
    assert!(!idle_screen.contains("Thinking..."));
    assert!(!idle_screen.contains('⣾'));

    app.submit_user_message("check status".into(), Vec::new());
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(4)));

    let thinking_screen = render_to_string(&app, 80, 14);
    let rows: Vec<&str> = thinking_screen.lines().collect();
    let activity_y = find_row(&thinking_screen, "⣾ Thinking... (4s)");
    let input_top_rule_y = rows
        .iter()
        .position(|r| {
            r.trim_end_matches(" MANUAL ").chars().all(|c| c == '─') && r.chars().count() == 80
        })
        .expect("input top border row");
    assert_eq!(activity_y + 1, input_top_rule_y);
    assert_eq!(rows[activity_y].chars().position(|c| c == '⣾'), Some(2));

    let status_row = rows.last().expect("statusline row");
    assert!(!status_row.contains("thinking"));

    app.tick_spinner();
    let ticked_screen = render_to_string(&app, 80, 14);
    assert!(ticked_screen.contains("⣽ Thinking... (4s)"));

    app.apply_agent_event(AgentEvent::TextDelta("working on it".into()));
    let streaming_screen = render_to_string(&app, 80, 14);
    assert!(streaming_screen.contains("⣽ Thinking... (4s)"));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        summary: None,
    });
    let tool_screen = render_to_string(&app, 80, 14);
    assert!(tool_screen.contains("⣽ Running bash... (4s)"));

    app.set_turn_started_at(None);
    let no_elapsed_screen = render_to_string(&app, 80, 14);
    assert!(no_elapsed_screen.contains("⣽ Running bash..."));
    assert!(!no_elapsed_screen.contains("Running bash... ("));

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    assert!(app.turn_started_at().is_none());
    assert_eq!(app.spinner_tick(), 0);
    let done_screen = render_to_string(&app, 80, 14);
    assert!(!done_screen.contains("Thinking..."));
    assert!(!done_screen.contains("Running bash..."));
}

#[test]
fn render_activity_indicator_formats_compact_elapsed_durations() {
    let cases = [(60, "(1m)"), (125, "(2m05s)"), (3660, "(1h01m)")];
    let mut app = test_app();
    app.submit_user_message("long task".into(), Vec::new());

    for (secs, expected) in cases {
        app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(secs)));
        let screen = render_to_string(&app, 80, 14);
        assert!(
            screen.contains(&format!("⣾ Thinking... {expected}")),
            "secs={secs} expected {expected} in:\n{screen}"
        );
    }
}

#[test]
fn activity_indicator_reconciles_turn_and_running_tool_elapsed_timers() {
    let base = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(base));
    app.submit_user_message("run checks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        summary: None,
    });

    app.set_elapsed_turn_secs_override(Some(10));
    let at_zero = render_to_string(&app, 80, 12);
    assert!(
        at_zero.contains("Running bash... (10s)"),
        "expected plain elapsed when tool elapsed < 1s:\n{at_zero}"
    );

    app.set_task_clock_override(Some(base + Duration::from_secs(3)));
    let diverged = render_to_string(&app, 80, 12);
    assert!(
        diverged.contains("Running bash... (turn 10s)"),
        "expected `(turn 10s)` when turn and tool elapsed diverge:\n{diverged}"
    );

    app.set_task_clock_override(Some(base + Duration::from_secs(9)));
    let aligned = render_to_string(&app, 80, 12);
    assert!(
        aligned.contains("Running bash... (10s)"),
        "expected plain elapsed when turn and tool elapsed are within 1s:\n{aligned}"
    );
}

#[test]
fn activity_indicator_summarizes_concurrent_tools_and_transitions_on_completion() {
    let base = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(base));
    app.submit_user_message("run concurrent tools".into(), Vec::new());

    app.set_task_clock_override(Some(base + Duration::from_secs(1)));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "read".into(),
        arguments: serde_json::json!({ "path": "src/lib.rs" }),
        summary: Some("src/lib.rs".into()),
    });
    app.set_task_clock_override(Some(base + Duration::from_secs(7)));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_2".into(),
        name: "grep".into(),
        arguments: serde_json::json!({ "pattern": "main" }),
        summary: Some("main".into()),
    });

    app.set_task_clock_override(Some(base + Duration::from_secs(10)));
    app.set_elapsed_turn_secs_override(Some(10));
    let two_aligned = render_to_string(&app, 80, 12);
    assert!(
        two_aligned.contains("Running 2 tools... (10s)"),
        "expected earliest tool elapsed (9s) to reconcile with turn (10s):\n{two_aligned}"
    );

    app.set_elapsed_turn_secs_override(Some(14));
    let two_diverged = render_to_string(&app, 80, 12);
    assert!(
        two_diverged.contains("Running 2 tools... (turn 14s)"),
        "expected `(turn 14s)` when turn exceeds earliest tool elapsed (9s) by >= 2s:\n{two_diverged}"
    );

    app.set_elapsed_turn_secs_override(Some(10));
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".into(),
        name: "read".into(),
        content: "fn main() {}".into(),
        is_error: false,
        display: None,
    });
    let one_remaining = render_to_string(&app, 80, 12);
    assert!(
        one_remaining.contains("Running grep... (turn 10s)"),
        "expected remaining single tool label with its own 3s vs 10s elapsed:\n{one_remaining}"
    );

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_2".into(),
        name: "grep".into(),
        content: "src/lib.rs:1".into(),
        is_error: false,
        display: None,
    });
    let none_remaining = render_to_string(&app, 80, 12);
    assert!(
        none_remaining.contains("Thinking... (10s)"),
        "expected Thinking after final concurrent tool completes:\n{none_remaining}"
    );

    // A stale running tool before a User turn boundary must not inflate count or elapsed.
    let mut bounded = test_app();
    bounded.set_task_clock_override(Some(base));
    bounded.submit_user_message("prior turn".into(), Vec::new());
    bounded.apply_agent_event(AgentEvent::ToolCallStart {
        id: "stale_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "sleep 60" }),
        summary: Some("sleep 60".into()),
    });
    bounded.set_task_clock_override(Some(base + Duration::from_secs(20)));
    bounded.submit_user_message("current turn".into(), Vec::new());
    bounded.set_task_clock_override(Some(base + Duration::from_secs(25)));
    bounded.apply_agent_event(AgentEvent::ToolCallStart {
        id: "cur_1".into(),
        name: "read".into(),
        arguments: serde_json::json!({ "path": "src/lib.rs" }),
        summary: Some("src/lib.rs".into()),
    });
    bounded.set_task_clock_override(Some(base + Duration::from_secs(30)));
    bounded.set_elapsed_turn_secs_override(Some(10));
    let bounded_screen = render_to_string(&bounded, 80, 12);
    assert!(
        bounded_screen.contains("Running read... (turn 10s)"),
        "prior-turn running tool must not inflate count or max elapsed:\n{bounded_screen}"
    );
}

#[test]
fn render_activity_indicator_detach_hint_lifecycle_hides_on_confirm_detach_and_drop() {
    let now = Instant::now();
    let detach = DetachHandle::new();
    let mut app = test_app();
    app.set_active_detach(Some(detach.clone()));
    app.submit_user_message("run build".into(), Vec::new());
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(125)));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        summary: None,
    });

    let unarmed = render_to_string(&app, 80, 14);
    assert!(
        !unarmed.contains("background"),
        "unarmed detach handle must not show detach hint:\n{unarmed}"
    );

    let guard = detach.arm_for_test(CancellationToken::new());
    let default_screen = render_to_string(&app, 80, 14);
    assert!(
        default_screen.contains("⣾ Running bash... (2m05s) · Ctrl+B Ctrl+B background"),
        "default detach hint missing:\n{default_screen}"
    );

    assert_eq!(app.handle_key_at(ctrl('b'), now), None);
    assert!(app.is_detach_confirm_pending());
    let armed_screen = render_to_string(&app, 80, 14);
    let armed_activity_row = armed_screen
        .lines()
        .find(|line| line.contains("Running bash..."))
        .expect("activity row while detach confirm pending");
    assert!(
        !armed_activity_row.contains("Ctrl+B Ctrl+B background"),
        "activity row detach hint must hide while detach confirm is pending:\n{armed_screen}"
    );
    assert!(
        armed_screen.contains("Press Ctrl+B again to move running task to background"),
        "urgent detach notice missing:\n{armed_screen}"
    );
    assert!(
        armed_screen.contains("Esc to cancel"),
        "Esc to cancel action hint missing:\n{armed_screen}"
    );

    assert_eq!(
        app.handle_key_at(key(KeyCode::Esc), now + Duration::from_millis(50)),
        None
    );
    assert!(!app.is_detach_confirm_pending());
    let restored_screen = render_to_string(&app, 80, 14);
    assert!(
        restored_screen.contains("⣾ Running bash... (2m05s) · Ctrl+B Ctrl+B background"),
        "detach hint should return after Esc cancel:\n{restored_screen}"
    );

    assert!(detach.request_detach());
    let detached_screen = render_to_string(&app, 80, 14);
    assert!(
        !detached_screen.contains("background"),
        "detach hint must disappear immediately after request_detach:\n{detached_screen}"
    );
    drop(guard);

    let guard2 = detach.arm_for_test(CancellationToken::new());
    assert!(render_to_string(&app, 80, 14).contains("Ctrl+B Ctrl+B background"));
    drop(guard2);
    assert!(!render_to_string(&app, 80, 14).contains("background"));
}

#[test]
fn render_activity_indicator_detach_hint_respects_glyphs_and_keybindings() {
    let detach = DetachHandle::new();
    let _guard = detach.arm_for_test(CancellationToken::new());

    let mut ascii_app = test_app().with_tui_config(preset_config("ascii"));
    ascii_app.set_active_detach(Some(detach.clone()));
    ascii_app.submit_user_message("run build".into(), Vec::new());
    ascii_app.set_turn_started_at(
        ascii_app
            .task_clock_now()
            .checked_sub(Duration::from_secs(5)),
    );
    let ascii_screen = render_to_string(&ascii_app, 80, 14);
    assert!(
        ascii_screen.contains("| Thinking... (5s) | Ctrl+B Ctrl+B background"),
        "ASCII detach hint missing:\n{ascii_screen}"
    );

    let rebound_toml = toml::toml! {
        "detach-task" = "ctrl+x ctrl+b"
    };
    let rebound_cfg = crate::input::keymap::parse_keybindings_table(rebound_toml)
        .expect("rebound keybindings should parse");
    let rebound_keymap =
        crate::input::keymap::Keymap::from_config(&rebound_cfg).expect("rebound keymap");
    let mut rebound_app = test_app().with_keymap(rebound_keymap);
    rebound_app.set_active_detach(Some(detach.clone()));
    rebound_app.submit_user_message("run build".into(), Vec::new());
    rebound_app.set_turn_started_at(
        rebound_app
            .task_clock_now()
            .checked_sub(Duration::from_secs(5)),
    );
    let rebound_screen = render_to_string(&rebound_app, 80, 14);
    assert!(
        rebound_screen.contains("⣾ Thinking... (5s) · Ctrl+X Ctrl+B background"),
        "rebound detach hint missing:\n{rebound_screen}"
    );

    let unbound_toml = toml::toml! {
        "detach-task" = []
    };
    let unbound_cfg = crate::input::keymap::parse_keybindings_table(unbound_toml)
        .expect("unbound keybindings should parse");
    let unbound_keymap =
        crate::input::keymap::Keymap::from_config(&unbound_cfg).expect("unbound keymap");
    let mut unbound_app = test_app().with_keymap(unbound_keymap);
    unbound_app.set_active_detach(Some(detach));
    unbound_app.submit_user_message("run build".into(), Vec::new());
    unbound_app.set_turn_started_at(
        unbound_app
            .task_clock_now()
            .checked_sub(Duration::from_secs(5)),
    );
    let unbound_screen = render_to_string(&unbound_app, 80, 14);
    assert!(
        unbound_screen.contains("⣾ Thinking... (5s)"),
        "activity indicator should still render when detach is unbound:\n{unbound_screen}"
    );
    assert!(
        !unbound_screen.contains("background"),
        "unbound detach-task must omit detach hint:\n{unbound_screen}"
    );
}

#[test]
fn render_activity_indicator_shows_waiting_for_approval_while_busy_with_permission_prompt() {
    let base = Instant::now();
    let detach = DetachHandle::new();
    let _guard = detach.arm_for_test(CancellationToken::new());

    // Place Input at the top so the permission overlay anchors below it, leaving the
    // above-input activity indicator visible while waiting for approval.
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![LayoutSlot::Input, LayoutSlot::Transcript];

    let mut app = test_app().with_tui_config(cfg.clone());
    app.set_task_clock_override(Some(base));
    app.set_active_detach(Some(detach));
    app.submit_user_message("run checks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        summary: None,
    });
    app.set_task_clock_override(Some(base + Duration::from_secs(3)));
    app.set_elapsed_turn_secs_override(Some(10));

    let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "bash",
        serde_json::json!({ "command": "cargo test" }),
        None,
        reply_tx,
    ));

    let waiting_screen = render_to_string(&app, 90, 20);
    assert!(
        waiting_screen.contains("Permission Required"),
        "permission prompt overlay should be visible:\n{waiting_screen}"
    );
    assert!(
        waiting_screen.contains("Waiting for approval... (10s)"),
        "activity indicator should show Waiting for approval... with plain elapsed time:\n{waiting_screen}"
    );
    assert!(
        !waiting_screen.contains("background"),
        "Waiting for approval... must suppress detach hint:\n{waiting_screen}"
    );

    _ = app.handle_key(key('y'));
    let resumed_screen = render_to_string(&app, 90, 20);
    assert!(
        resumed_screen.contains("Running bash... (turn 10s)")
            && resumed_screen.contains("background"),
        "resolving permission prompt should restore tool status and detach hint:\n{resumed_screen}"
    );

    let mut idle_app = test_app().with_tui_config(cfg);
    let (idle_tx, _idle_rx) = tokio::sync::oneshot::channel();
    idle_app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "bash",
        serde_json::json!({ "command": "ls" }),
        None,
        idle_tx,
    ));
    let idle_screen = render_to_string(&idle_app, 90, 20);
    assert!(
        !idle_screen.contains("Waiting for approval..."),
        "idle status must not render an activity spinner:\n{idle_screen}"
    );
}

#[test]
fn render_activity_indicator_uses_preset_and_custom_spinner_frames() {
    assert_spinner_frames(
        preset_config("ascii"),
        "run ascii",
        2,
        &["|", "/", "-", "\\", "|"],
    );
    assert_spinner_frames(
        preset_config("nerd"),
        "run nerd",
        3,
        &[
            "\u{ee06}", "\u{ee07}", "\u{ee08}", "\u{ee09}", "\u{ee0a}", "\u{ee0b}", "\u{ee06}",
        ],
    );

    let mut cfg = TuiConfig::default();
    cfg.glyphs.spinner = GlyphFrames::Single("*".into());
    assert_spinner_frames(cfg, "run static", 1, &["*", "*", "*"]);
}

#[test]
fn render_activity_indicator_hides_when_disabled_in_chrome_config() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.activity_indicator = false;
    let mut app = test_app().with_tui_config(cfg);

    app.submit_user_message("check status".into(), Vec::new());
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(4)));
    assert!(!app.needs_spinner());

    let thinking_screen = render_to_string(&app, 80, 14);
    assert!(!thinking_screen.contains("Thinking..."));
    assert!(!thinking_screen.contains('⣾'));

    app.apply_agent_event(AgentEvent::TextDelta("working on it".into()));
    assert!(!app.needs_spinner());
    let streaming_screen = render_to_string(&app, 80, 14);
    assert!(!streaming_screen.contains("Thinking..."));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        summary: None,
    });
    assert!(app.needs_spinner());
    let tool_screen = render_to_string(&app, 80, 14);
    assert!(!tool_screen.contains("Running bash..."));
    assert!(tool_screen.contains("bash"));

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".into(),
        name: "bash".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    assert!(!app.needs_spinner());

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    assert!(!app.needs_spinner());

    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "checking diff",
        TeammateState::Running,
    ));
    assert!(app.needs_spinner());
}

#[test]
fn render_subagent_strip_appears_below_input_only_when_active() {
    let mut app = test_app();
    let idle_screen = render_snapshot(&app, 80, 12);
    assert!(!idle_screen.contains("reviewer"));
    assert!(!idle_screen.contains("waiting"));

    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "checking diff",
        TeammateState::Running,
    ));
    app.apply_team_event(spawn_subagent_event("tester", "", TeammateState::Waiting));

    let active = render_snapshot(&app, 80, 12);

    app.tick_spinner();
    let ticked_screen = render_to_string(&app, 80, 12);
    assert!(
        ticked_screen.contains("⣽ reviewer · checking diff") && ticked_screen.contains("  0s"),
        "{ticked_screen}"
    );

    app.apply_team_event(spawn_subagent_event("reviewer", "", TeammateState::Running));
    let compact = render_snapshot(&app, 80, 12);

    assert_snapshot!(render_snapshot_matrix([
        ("active", active),
        ("compact", compact),
    ]));

    app.apply_team_event(ox_core::subagent::TeamEvent::StateChanged {
        name: "reviewer".into(),
        model: TEST_MODEL.to_owned(),
        state: TeammateState::Completed,
        turns: 1,
        session_id: None,
    });
    app.apply_team_event(ox_core::subagent::TeamEvent::StateChanged {
        name: "tester".into(),
        model: TEST_MODEL.to_owned(),
        state: TeammateState::Completed,
        turns: 1,
        session_id: None,
    });
    assert!(app.focus_task_strip());
    app.handle_key(key('x'));
    assert_eq!(render_snapshot(&app, 80, 12), idle_screen);
}

#[test]
fn background_task_strip_respects_segments_config_and_omits_model_for_plugin_tasks() {
    let mut cfg = TuiConfig::default();
    cfg.tasks.segments = vec![TaskStripSegment::Model, TaskStripSegment::Summary];
    let mut app = test_app().with_tui_config(cfg);
    app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
        ox_core::subagent::TeammateSnapshot {
            name: "reviewer".into(),
            description: "audit code".into(),
            profile: None,
            model: TEST_MODEL.into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: ox_core::subagent::SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 0,
            session_id: None,
        },
    ));
    app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "bg-1",
        "bash",
        "cargo test",
        Some("running workspace tests"),
    ));

    let screen = render_to_string(&app, 90, 12);
    assert!(
        screen.contains(&format!("reviewer · {TEST_MODEL} · audit code")),
        "expected model and summary without elapsed in:\n{screen}"
    );
    assert!(
        screen.contains("cargo test · running workspace tests"),
        "expected plugin task without model or elapsed in:\n{screen}"
    );
    assert!(
        !screen.contains("0s"),
        "elapsed segment should be omitted when not configured:\n{screen}"
    );

    let mut minimal_cfg = TuiConfig::default();
    minimal_cfg.tasks.segments.clear();
    app = app.with_tui_config(minimal_cfg);
    let minimal = render_to_string(&app, 90, 12);
    assert!(minimal.contains("reviewer"));
    assert!(minimal.contains("cargo test"));
    assert!(!minimal.contains(&format!("reviewer · {TEST_MODEL}")));
    assert!(!minimal.contains("audit code"));
    assert!(!minimal.contains("running workspace tests"));
}

#[test]
fn task_strip_contrast_right_aligned_elapsed_and_narrow_degradation() {
    for &theme_name in Theme::builtin_names() {
        let theme = Theme::by_name(theme_name).expect("builtin theme");
        let mut app = test_app().with_theme(theme.clone());
        app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
            ox_core::subagent::TeammateSnapshot {
                name: "reviewer".into(),
                description: "audit code".into(),
                profile: None,
                model: TEST_MODEL.into(),
                reasoning_effort: None,
                context_window: None,
                usage: ox_core::client::Usage::default(),
                lifecycle: ox_core::subagent::SpawnLifecycle::OneShot,
                state: TeammateState::Running,
                turns: 0,
                session_id: None,
            },
        ));

        let buf = render_buffer(&app, 80, 12);
        let screen = render_to_string(&app, 80, 12);
        let (name_col, row) = find_text(&buf, "reviewer");
        let (model_col, _) = find_text(&buf, TEST_MODEL);
        let (summary_col, _) = find_text(&buf, "audit code");
        assert_cell_style(
            &buf[(name_col, row)],
            theme.overlay.item,
            theme_name,
            "name",
        );
        assert_cell_style(&buf[(model_col, row)], theme.tool.body, theme_name, "model");
        assert_cell_style(
            &buf[(summary_col, row)],
            theme.overlay.item,
            theme_name,
            "summary",
        );
        let row_line = screen.lines().nth(usize::from(row)).expect("task row");
        assert!(
            row_line.ends_with("  0s · ↓ focus"),
            "theme {theme_name}: elapsed and focus cue should be right-aligned with >= 2-space gap: {row_line:?}"
        );

        let narrow_20 = render_to_string(&app, 20, 12);
        assert!(
            narrow_20.contains("review"),
            "theme {theme_name}: narrow 20-col viewport stays readable:\n{narrow_20}"
        );
    }
}

#[test]
fn background_task_strip_windows_rows_with_overflow_and_focus_hints() {
    let mut cfg = TuiConfig::default();
    cfg.tasks.max_visible = 2;
    let mut app = test_app().with_tui_config(cfg);
    for idx in 1..=4 {
        app.apply_team_event(spawn_subagent_event(
            &format!("worker-{idx}"),
            &format!("step {idx}"),
            TeammateState::Running,
        ));
    }

    let unfocused = render_to_string(&app, 80, 14);
    assert!(unfocused.contains("  ⣾ worker-1 · step 1"), "{unfocused}");
    assert!(unfocused.contains("  ⣾ worker-2 · step 2"), "{unfocused}");
    assert!(!unfocused.contains("worker-3"), "{unfocused}");
    assert!(!unfocused.contains("↑ "), "{unfocused}");
    assert!(
        unfocused.contains("  ↓ 2 more · ↓ focus"),
        "expected unfocused overflow row with focus hint in:\n{unfocused}"
    );
    let unfocused_input_y = find_row(&unfocused, "Ask anything...");

    assert!(app.focus_task_strip());
    let focused_top = render_to_string(&app, 80, 14);
    assert_eq!(
        find_row(&focused_top, "Ask anything..."),
        unfocused_input_y,
        "focusing task strip with overflow must cause zero row shift:\n{focused_top}"
    );
    assert!(
        focused_top.contains("› ⣾ worker-1 · step 1"),
        "expected selected first row in:\n{focused_top}"
    );
    assert!(
        focused_top.contains("  ↓ 2 more · ↑/↓ select · Enter open · k cancel · Esc/q back"),
        "expected focused active task strip footer hints without x dismiss:\n{focused_top}"
    );

    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    let focused_mid = render_to_string(&app, 80, 14);
    assert!(focused_mid.contains("  ↑ 1 more"), "{focused_mid}");
    assert!(
        focused_mid.contains("  ⣾ worker-2 · step 2"),
        "{focused_mid}"
    );
    assert!(
        focused_mid.contains("› ⣾ worker-3 · step 3"),
        "{focused_mid}"
    );
    assert!(
        focused_mid.contains("  ↓ 1 more"),
        "expected middle window overflow row in:\n{focused_mid}"
    );

    let hits = app.take_hit_map();
    let row_y = focused_mid
        .lines()
        .position(|line| line.contains("worker-3"))
        .expect("worker-3 row");
    assert_eq!(
        hits.hit_test(5, u16::try_from(row_y).expect("row fits u16")),
        Some(HitTarget::TaskChip(2))
    );
    app.set_hit_map(hits);

    app.handle_key(key(KeyCode::Down));
    let focused_bottom = render_to_string(&app, 80, 14);
    assert!(focused_bottom.contains("  ↑ 2 more"), "{focused_bottom}");
    assert!(
        focused_bottom.contains("› ⣾ worker-4 · step 4"),
        "{focused_bottom}"
    );
    assert!(!focused_bottom.contains("  ↓ "), "{focused_bottom}");
    assert!(
        focused_bottom.contains("  ↑/↓ select · Enter open · k cancel · Esc/q back"),
        "expected focused active task strip footer hints without x dismiss:\n{focused_bottom}"
    );
}

#[test]
fn background_task_strip_focused_degrades_cleanly_on_narrow_and_ascii_terminals() {
    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let mut cfg =
        resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new()).expect("resolve ascii");
    cfg.tasks.max_visible = 1;
    let mut app = test_app().with_tui_config(cfg);
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "checking long summary text",
        TeammateState::Running,
    ));
    app.apply_team_event(spawn_subagent_event(
        "tester",
        "waiting for tests",
        TeammateState::Running,
    ));

    let unfocused = render_to_string(&app, 60, 12);
    assert!(unfocused.contains("  v 1 more | Down focus"), "{unfocused}");

    assert!(app.focus_task_strip());
    app.handle_key(key(KeyCode::Down));
    let focused = render_to_string(&app, 80, 12);
    assert!(focused.contains("  ^ 1 more"), "{focused}");
    assert!(focused.contains("> "), "{focused}");
    assert!(
        focused.contains("Up/Down select | Enter open | k cancel | Esc/q back"),
        "{focused}"
    );

    let narrow = render_to_string(&app, 30, 12);
    assert!(narrow.contains("Enter open"), "{narrow}");
    assert!(narrow.contains("Esc/q back"), "{narrow}");
    assert!(!narrow.contains("k cancel"), "{narrow}");
    assert!(!narrow.contains("Up/Down select"), "{narrow}");

    for tiny in [0_u16, 1, 2, 5, 10] {
        _ = render_to_string(&app, tiny, 12);
    }
}

#[test]
fn background_task_strip_clamps_height_to_viewport_preserving_transcript_and_selection() {
    let mut cfg = TuiConfig::default();
    cfg.tasks.max_visible = 20;
    let mut app = test_app().with_tui_config(cfg);
    app.submit_user_message("keep transcript visible".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    for idx in 1..=12 {
        app.apply_team_event(spawn_subagent_event(
            &format!("worker-{idx}"),
            &format!("job {idx}"),
            TeammateState::Running,
        ));
    }

    assert!(app.focus_task_strip());
    for _ in 0..8 {
        app.handle_key(key(KeyCode::Down));
    }
    assert_eq!(app.selected_task_index(), Some(8));

    let medium = render_to_string(&app, 80, 16);
    assert!(medium.contains("keep transcript visible"), "{medium}");
    assert!(medium.contains("› ⣾ worker-9 · job 9"), "{medium}");
    assert!(medium.contains("  ↓ 3 more"), "{medium}");

    // Minimum reserved rows without task strip: transcript(3) + system_status(1) + input(3) = 7.
    let short = render_to_string(&app, 80, 11);
    assert!(short.contains("keep transcript visible"), "{short}");
    assert!(short.contains("  ↑ 7 more"), "{short}");
    assert!(short.contains("› ⣾ worker-9 · job 9"), "{short}");
    assert!(short.contains("  ↓ 3 more"), "{short}");

    let two_row_budget = render_to_string(&app, 80, 9);
    assert!(
        two_row_budget.contains("keep transcript visible"),
        "{two_row_budget}"
    );
    assert!(
        two_row_budget.contains("› ⣾ worker-9 · job 9"),
        "{two_row_budget}"
    );
    assert!(two_row_budget.contains("  ↓ 3 more"), "{two_row_budget}");

    let one_row_budget = render_to_string(&app, 80, 8);
    assert!(
        one_row_budget.contains("keep transcript visible"),
        "{one_row_budget}"
    );
    assert!(
        one_row_budget.contains("› ⣾ worker-9 · job 9"),
        "{one_row_budget}"
    );
    assert!(!one_row_budget.contains("  ↓ "), "{one_row_budget}");

    let zero_budget = render_to_string(&app, 80, 7);
    assert!(
        zero_budget.contains("keep transcript visible"),
        "{zero_budget}"
    );
    assert!(!zero_budget.contains("worker-9"), "{zero_budget}");
}

#[test]
fn background_task_strip_renders_finished_group_summary_ascii_and_adapted_footer() {
    let mut app = test_app();
    app.apply_team_event(spawn_subagent_event(
        "done-1",
        "finished first",
        TeammateState::Completed,
    ));
    app.apply_team_event(spawn_subagent_event(
        "failed-1",
        "error output",
        TeammateState::Failed("boom".into()),
    ));
    app.apply_team_event(spawn_subagent_event(
        "cancelled-1",
        "stopped early",
        TeammateState::Cancelled,
    ));
    app.apply_team_event(spawn_subagent_event(
        "active-1",
        "working now",
        TeammateState::Running,
    ));

    let unfocused_buf = render_buffer(&app, 80, 12);
    let unfocused = render_to_string(&app, 80, 12);
    assert!(
        unfocused.contains("  ⣾ active-1 · working now") && unfocused.contains("  0s"),
        "{unfocused}"
    );
    assert!(
        unfocused.contains("  ▸ 1 completed · 1 failed · 1 cancelled"),
        "expected collapsed finished group summary in:\n{unfocused}"
    );
    assert!(!unfocused.contains("done-1"), "{unfocused}");
    assert!(!unfocused.contains("failed-1"), "{unfocused}");
    assert!(!unfocused.contains("cancelled-1"), "{unfocused}");
    let (failed_col, failed_row) = find_text(&unfocused_buf, "1 failed");
    assert_eq!(
        Some(unfocused_buf[(failed_col, failed_row)].fg),
        app.theme().tool.error.fg
    );

    assert!(app.focus_task_strip());
    app.handle_key(key(KeyCode::Down));
    let focused_buf = render_buffer(&app, 80, 12);
    let focused_collapsed = render_to_string(&app, 80, 12);
    assert!(
        focused_collapsed.contains("› ▸ 1 completed · 1 failed · 1 cancelled"),
        "{focused_collapsed}"
    );
    assert!(
        focused_collapsed.contains("↑/↓ select · Enter expand · x dismiss all · Esc/q back"),
        "{focused_collapsed}"
    );
    let (sel_failed_col, sel_failed_row) = find_text(&focused_buf, "1 failed");
    let sel_cell = &focused_buf[(sel_failed_col, sel_failed_row)];
    assert_eq!(Some(sel_cell.fg), app.theme().overlay.selected.fg);
    assert_eq!(Some(sel_cell.bg), app.theme().overlay.selected.bg);
    assert_eq!(sel_cell.modifier, app.theme().overlay.selected.add_modifier);

    app.handle_key(key(KeyCode::Enter));
    let focused_expanded = render_to_string(&app, 80, 16);
    assert!(
        focused_expanded.contains("› ▾ 1 completed · 1 failed · 1 cancelled"),
        "{focused_expanded}"
    );
    assert!(
        focused_expanded.contains("↑/↓ select · Enter collapse · x dismiss all · Esc/q back"),
        "{focused_expanded}"
    );
    assert!(
        focused_expanded.contains("cancelled-1"),
        "{focused_expanded}"
    );
    assert!(focused_expanded.contains("failed-1"), "{focused_expanded}");
    assert!(focused_expanded.contains("done-1"), "{focused_expanded}");

    // Selecting an individual finished task must offer `x dismiss` and omit `k cancel`.
    app.handle_key(key(KeyCode::Down));
    let selected_finished = render_to_string(&app, 80, 16);
    assert!(
        selected_finished.contains("x dismiss") && !selected_finished.contains("k cancel"),
        "finished task footer must show x dismiss without k cancel:\n{selected_finished}"
    );
    app.handle_key(key(KeyCode::Up));

    let hits = app.take_hit_map();
    let group_row = focused_expanded
        .lines()
        .position(|line| line.contains("1 completed"))
        .expect("finished group row");
    assert_eq!(
        hits.hit_test(5, u16::try_from(group_row).expect("row fits u16")),
        Some(HitTarget::TaskFinishedToggle)
    );
    app.set_hit_map(hits);

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
        .expect("resolve ascii preset");
    app = app.with_tui_config(ascii_cfg);
    let ascii_expanded = render_to_string(&app, 80, 16);
    assert!(
        ascii_expanded.contains("> v 1 completed | 1 failed | 1 cancelled"),
        "{ascii_expanded}"
    );
}

#[test]
fn render_pending_steering_strip_above_input() {
    let png = attachment_from_bytes(
        b"\x89PNG\r\n\x1a\nfake",
        "image/png",
        Some("shot.png".into()),
        1024,
    )
    .expect("encode png");
    let pdf = attachment_from_bytes(
        b"%PDF-1.7\n",
        "application/pdf",
        Some("spec.pdf".into()),
        1024,
    )
    .expect("encode pdf");

    let mut app = test_app();
    app.submit_user_message("initial".into(), Vec::new());
    app.set_turn_started_at(None);

    let (tx, rx) = steering_channel();
    app.set_active_steering(Some(tx.clone()));

    let empty_screen = render_to_string(&app, 80, 14);
    assert!(!empty_screen.contains("Queued:"));

    tx.send(
        SteeringMessage::new("line one\n  line two", vec![png.clone()]),
        SteeringMode::Queue,
    )
    .expect("queue item 1");
    tx.send(
        SteeringMessage::new("", vec![png.clone(), pdf.clone()]),
        SteeringMode::Queue,
    )
    .expect("queue item 2");

    let row1 = "↳ Queued: line one line two [◫ Image #1: shot.png]";
    let row2 = "↳ Queued: [◫ Image #2: shot.png] [◫ PDF #3: spec.pdf]";
    let two_items = render_to_string(&app, 80, 14);
    let activity_row = find_row(&two_items, "Thinking...");
    let queued_row_1 = find_row(&two_items, row1);
    let queued_row_2 = find_row(&two_items, row2);
    let input_row = two_items
        .lines()
        .enumerate()
        .filter(|(_, row)| row.contains('❯'))
        .map(|(idx, _)| idx)
        .last()
        .expect("expected input prompt row");
    assert!(activity_row < queued_row_1);
    assert_eq!(queued_row_1 + 1, queued_row_2);
    assert!(queued_row_2 < input_row);

    for i in 3..=9 {
        tx.send(format!("queued item {i}"), SteeringMode::Queue)
            .expect("queue item");
    }
    let overflow_screen = render_to_string(&app, 80, 20);
    assert!(overflow_screen.contains(row1));
    assert!(overflow_screen.contains(row2));
    assert!(overflow_screen.contains("↳ Queued: queued item 7"));
    assert!(overflow_screen.contains("… +2 more queued"));
    assert!(!overflow_screen.contains("queued item 8"));

    let narrow = render_to_string(&app, 20, 20);
    assert!(narrow.contains("↳ Queued:"));

    let mut ascii_app = test_app().with_tui_config(preset_config("ascii"));
    ascii_app.submit_user_message("initial".into(), Vec::new());
    ascii_app.set_turn_started_at(None);
    ascii_app.set_active_steering(Some(tx.clone()));
    let ascii_screen = render_to_string(&ascii_app, 80, 20);
    assert!(ascii_screen.contains("> Queued: line one line two [Image #1: shot.png]"));
    assert!(ascii_screen.contains("... +2 more queued"));
    assert!(ascii_screen.is_ascii());

    while tx.pop_last().is_some() {}
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("injected"),
        mode: SteeringMode::Queue,
        origin: ox_core::agent::SteeringOrigin::User,
    });
    assert!(!render_to_string(&app, 80, 14).contains("Queued:"));

    tx.send("leftover on done", SteeringMode::Queue)
        .expect("queue leftover");
    assert!(render_to_string(&app, 80, 14).contains("Queued:"));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("initial")],
    });
    assert!(!render_to_string(&app, 80, 14).contains("Queued:"));

    app.submit_user_message("turn 2".into(), Vec::new());
    app.set_active_steering(Some(tx.clone()));
    tx.send("leftover on error", SteeringMode::Queue)
        .expect("queue leftover on error");
    assert!(render_to_string(&app, 80, 14).contains("Queued:"));
    app.apply_agent_event(AgentEvent::Error("boom".into()));
    assert!(!render_to_string(&app, 80, 14).contains("Queued:"));

    app.submit_user_message("turn 3".into(), Vec::new());
    app.set_active_steering(Some(tx.clone()));
    tx.send("leftover on interrupt", SteeringMode::Queue)
        .expect("queue leftover on interrupt");
    assert!(render_to_string(&app, 80, 14).contains("Queued:"));
    assert!(app.handle_key(ctrl('c')).is_some());
    assert!(!render_to_string(&app, 80, 14).contains("Queued:"));
    drop(tx);
    drop(rx);
}

#[test]
fn attachment_chips_progress_monotonically_across_transcript_pending_steering_and_composer() {
    let att = |name: &str| {
        attachment_from_bytes(
            b"\x89PNG\r\n\x1a\nfake",
            "image/png",
            Some(name.into()),
            1024,
        )
        .expect("encode png")
    };

    let mut app = test_app();
    app.submit_user_message("first".into(), vec![att("a.png")]);
    app.set_turn_started_at(None);

    let (tx, mut rx) = steering_channel();
    app.set_active_steering(Some(tx.clone()));

    tx.send(
        SteeringMessage::new("queued one", vec![att("b.png")]),
        SteeringMode::Queue,
    )
    .expect("queue steering 1");
    tx.send(
        SteeringMessage::new("queued two", vec![att("c.png")]),
        SteeringMode::Queue,
    )
    .expect("queue steering 2");
    app.set_active_steering(Some(tx));
    app.attach_bytes(b"\x89PNG\r\n\x1a\nfake", "image/png", Some("d.png".into()));

    let before_inject = render_to_string(&app, 100, 18);
    assert!(
        before_inject.contains("first [◫ Image #1: a.png]"),
        "transcript should show #1:\n{before_inject}"
    );
    assert!(
        before_inject.contains("↳ Queued: queued one [◫ Image #2: b.png]"),
        "first queued steering should show #2:\n{before_inject}"
    );
    assert!(
        before_inject.contains("↳ Queued: queued two [◫ Image #3: c.png]"),
        "second queued steering should show #3:\n{before_inject}"
    );
    assert!(
        before_inject.contains("[◫ Image #4: d.png]"),
        "composer should show #4:\n{before_inject}"
    );

    let (injected_msg, injected_mode) = rx.try_recv().expect("consume first steering item");
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: injected_msg.into_message(),
        mode: injected_mode,
        origin: ox_core::agent::SteeringOrigin::User,
    });

    let after_inject = render_to_string(&app, 100, 18);
    assert!(
        after_inject.contains("first [◫ Image #1: a.png]"),
        "transcript should retain #1:\n{after_inject}"
    );
    assert!(
        after_inject.contains("queued one [◫ Image #2: b.png]"),
        "injected steering should appear in transcript as #2:\n{after_inject}"
    );
    assert!(
        after_inject.contains("↳ Queued: queued two [◫ Image #3: c.png]"),
        "remaining queued steering should stay #3:\n{after_inject}"
    );
    assert!(
        after_inject.contains("[◫ Image #4: d.png]"),
        "composer chip should stay #4:\n{after_inject}"
    );
}

#[test]
fn render_contextual_hint_anchors_chrome_and_dismisses_with_esc() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    app.set_statusline_lines(parse_ansi_lines([TEST_MODEL]));
    let without_hint = render_snapshot(&app, 100, 20);
    let input_y_without = find_row(&without_hint, "Ask anything...");
    let status_y_without = find_row(&without_hint, TEST_MODEL);

    activate_dynamic_hint(&mut app, "test.tip", "Try /stats for token usage");
    assert!(app.active_hint().is_some());

    let with_tip = render_snapshot(&app, 100, 20);
    assert_snapshot!(with_tip);
    let hint_y = find_row(&with_tip, "✦ Tip  Try /stats for token usage · Esc dismiss");
    let input_y_with = find_row(&with_tip, "Ask anything...");
    let status_y_with = find_row(&with_tip, TEST_MODEL);

    assert_eq!(input_y_with, input_y_without);
    assert_eq!(status_y_with, status_y_without);
    assert!(hint_y < input_y_with);

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.active_hint().is_none());
    assert_eq!(render_snapshot(&app, 100, 20), without_hint);
}

#[test]
fn render_hints_slot_shows_active_tip_and_collapses_when_empty() {
    let mut config = TuiConfig {
        show_welcome: false,
        ..TuiConfig::default()
    };
    config.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    let mut app = test_app().with_tui_config(config);

    let empty = render_snapshot(&app, 100, 20);

    activate_dynamic_hint(&mut app, "test.slot", "Press Ctrl+O to expand");

    let with_tip = render_snapshot(&app, 100, 20);

    assert_snapshot!(render_snapshot_matrix([
        ("empty", empty),
        ("with_tip", with_tip),
    ]));
}

#[test]
fn system_status_row_priority_colocation_and_narrow_suppression() {
    // Priority: Notice > ActionHint (Esc send now) > Tip, and hit targets only on Notice.
    let mut app = test_app();
    app.submit_user_message("initial".into(), Vec::new());
    app.set_turn_started_at(None);
    let (tx, _rx) = steering_channel();
    tx.send(SteeringMessage::text("queued work"), SteeringMode::Queue)
        .expect("queue steering");
    app.set_active_steering(Some(tx.clone()));
    activate_dynamic_hint(&mut app, "test.priority", "Try /stats");
    app.notices_mut().upsert(Notice::new(
        "test.notice",
        NoticeSeverity::Warn,
        "Plugin restarting",
    ));

    let with_notice = render_buffer(&app, 100, 14);
    let with_notice_text = buffer_text(&with_notice);
    let (nx, ny) = find_text(&with_notice, "⚠ Plugin restarting");
    assert!(!with_notice_text.contains("Esc send now"));
    assert!(!with_notice_text.contains("Try /stats"));
    assert_eq!(
        app.hit_map().borrow().hit_test(nx, ny),
        Some(HitTarget::NoticeBar)
    );

    // Clearing the notice reveals ActionHint co-located on the bottom steering row, with no
    // NoticeBar hit.
    app.notices_mut().remove("test.notice");
    let with_action_hint = render_buffer(&app, 100, 14);
    let with_action_hint_text = buffer_text(&with_action_hint);
    let (ax, ay) = find_text(&with_action_hint, "Esc send now");
    let (_, act_y) = find_text(&with_action_hint, "Thinking...");
    let (_, queued_y) = find_text(&with_action_hint, "↳ Queued: queued work");
    assert_eq!(queued_y, act_y + 1);
    assert_eq!(
        ay, queued_y,
        "action hint should pin to the bottom pending steering row"
    );
    assert!(!with_action_hint_text.contains("Try /stats"));
    assert_ne!(
        app.hit_map().borrow().hit_test(ax, ay),
        Some(HitTarget::NoticeBar)
    );

    // Clearing steering reveals Tip co-located with activity, with no NoticeBar hit.
    while tx.pop_last().is_some() {}
    let with_tip = render_buffer(&app, 100, 14);
    let (tx_col, ty) = find_text(&with_tip, "Try /stats");
    let (_, tip_act_y) = find_text(&with_tip, "Thinking...");
    assert_eq!(ty, tip_act_y, "activity and tip should co-locate");
    assert_ne!(
        app.hit_map().borrow().hit_test(tx_col, ty),
        Some(HitTarget::NoticeBar)
    );

    // Narrow width: Notice stacks into 2 rows, while ActionHint and Tip suppress without stacking.
    let narrow_tip = render_to_string(&app, 36, 14);
    assert!(narrow_tip.contains("Thinking..."));
    assert!(
        !narrow_tip.contains("Try /stats"),
        "narrow busy viewport must suppress Tip instead of stacking:\n{narrow_tip}"
    );
    assert_eq!(
        find_row(&narrow_tip, "Thinking...") + 1,
        find_row(&narrow_tip, "MANUAL"),
        "suppressed Tip must keep SystemStatusRow at 1 row:\n{narrow_tip}"
    );

    tx.send(SteeringMessage::text("queued narrow"), SteeringMode::Queue)
        .expect("queue narrow");
    let narrow_action = render_to_string(&app, 28, 14);
    assert!(narrow_action.contains("Thinking..."));
    assert!(
        !narrow_action.contains("Esc send now"),
        "narrow busy viewport must suppress ActionHint instead of stacking:\n{narrow_action}"
    );

    while tx.pop_last().is_some() {}
    app.notices_mut().upsert(Notice::new(
        "test.stack",
        NoticeSeverity::Warn,
        "Stacking notice message",
    ));
    let narrow_notice = render_to_string(&app, 32, 14);
    assert_eq!(
        find_row(&narrow_notice, "Thinking...") + 1,
        find_row(&narrow_notice, "Stacking notice"),
        "Notice must stack below activity onto a dedicated bottom row when narrow:\n{narrow_notice}"
    );
    assert_eq!(
        find_row(&narrow_notice, "Stacking notice") + 1,
        find_row(&narrow_notice, "MANUAL"),
        "Stacked Notice must sit flush above input:\n{narrow_notice}"
    );
    app.notices_mut().remove("test.stack");

    // Narrow idle Tip drops `· Esc dismiss` before truncating the tip body.
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    let narrow_idle_tip = render_to_string(&app, 26, 14);
    assert!(
        narrow_idle_tip.contains("Try /stats"),
        "narrow idle Tip should keep message body:\n{narrow_idle_tip}"
    );
    assert!(
        !narrow_idle_tip.contains("Esc dismiss"),
        "narrow idle Tip should drop Esc dismiss first:\n{narrow_idle_tip}"
    );
}

#[test]
fn system_status_row_spacing_explicit_hints_and_jump_pill() {
    // Zero stray blank rows: empty transcript + idle Tip sits directly above input,
    // and non-empty transcript + Tip has one SystemStatusGap row above SystemStatusRow.
    let mut empty_app = test_app();
    activate_dynamic_hint(&mut empty_app, "test.empty", "Empty transcript tip");
    let empty_screen = render_to_string(&empty_app, 80, 12);
    assert_eq!(
        find_row(&empty_screen, "Empty transcript tip") + 1,
        find_row(&empty_screen, "MANUAL"),
        "empty transcript + Tip must sit directly above input without stray blank rows:\n{empty_screen}"
    );

    let filled_prompt = indoc! {"
        l1
        l2
        l3
        l4
        l5
        l6
        l7
        l8"
    };
    let mut filled_app = test_app();
    filled_app.submit_user_message(filled_prompt.into(), Vec::new());
    filled_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    activate_dynamic_hint(&mut filled_app, "test.filled", "Filled transcript tip");
    let filled_screen = render_to_string(&filled_app, 80, 12);
    let tip_y = find_row(&filled_screen, "Filled transcript tip");
    let rows: Vec<&str> = filled_screen.lines().collect();
    assert!(
        !rows[tip_y - 2].trim().is_empty(),
        "transcript should end directly above the 1-row SystemStatusGap:\n{filled_screen}"
    );
    assert!(
        rows[tip_y - 1].trim().is_empty(),
        "expected 1-row SystemStatusGap above SystemStatusRow:\n{filled_screen}"
    );
    assert_eq!(
        tip_y + 1,
        find_row(&filled_screen, "MANUAL"),
        "SystemStatusRow must sit directly above input with zero stray blank rows:\n{filled_screen}"
    );

    // Explicit LayoutSlot::Hints renders Tip only in the Hints slot, never in SystemStatusRow.
    let mut explicit_cfg = TuiConfig::default();
    explicit_cfg.layout.slots.push(LayoutSlot::Hints);
    let mut explicit_app = test_app().with_tui_config(explicit_cfg);
    activate_dynamic_hint(&mut explicit_app, "test.explicit", "Explicit slot only");
    let explicit_screen = render_to_string(&explicit_app, 80, 14);
    assert_eq!(
        explicit_screen.matches("Explicit slot only").count(),
        1,
        "explicit LayoutSlot::Hints must not duplicate Tip onto SystemStatusRow:\n{explicit_screen}"
    );
    assert!(
        find_row(&explicit_screen, "Explicit slot only") > find_row(&explicit_screen, "MANUAL"),
        "explicit LayoutSlot::Hints should render below input:\n{explicit_screen}"
    );

    // Jump-to-bottom pill respects right-aligned Tip on SystemStatusRow.
    let mut scroll_app = app_with_scrollable_history();
    _ = render_buffer(&scroll_app, 100, 14);
    scroll_app.handle_key(key(KeyCode::PageUp));
    assert!(scroll_app.scroll() > 0);
    activate_dynamic_hint(&mut scroll_app, "test.jump", "Try /diff");
    let wide_jump = render_buffer(&scroll_app, 100, 14);
    let (_, tip_row) = find_text(&wide_jump, "Try /diff");
    let (pill_x, pill_y) = find_text(&wide_jump, JUMP_PILL);
    assert_eq!(
        pill_y, tip_row,
        "wide viewport should co-locate jump pill with Tip on SystemStatusRow"
    );
    assert_eq!(
        scroll_app.hit_map().borrow().hit_test(pill_x + 1, pill_y),
        Some(HitTarget::JumpToBottom)
    );
}

#[test]
fn pending_steering_plan_scales_to_eight_rows_and_respects_short_viewports() {
    let mut app = test_app();
    app.submit_user_message("initial".into(), Vec::new());
    app.set_turn_started_at(None);
    let (tx, _rx) = steering_channel();
    for i in 1..=8 {
        tx.send(format!("steer item {i}"), SteeringMode::Queue)
            .expect("queue steering");
    }
    app.set_active_steering(Some(tx.clone()));

    // Tall viewport: all 8 queued items fit with no overflow row.
    let eight_screen = render_to_string(&app, 80, 20);
    for i in 1..=8 {
        assert!(
            eight_screen.contains(&format!("↳ Queued: steer item {i}")),
            "expected all 8 queued items on tall viewport (missing item {i}):\n{eight_screen}"
        );
    }
    assert!(
        !eight_screen.contains("more queued"),
        "8 items must not show overflow row:\n{eight_screen}"
    );

    // 9th item triggers 7 visible + `+2 more queued` (never `+1 more queued`).
    tx.send("steer item 9", SteeringMode::Queue)
        .expect("queue 9th item");
    let nine_screen = render_to_string(&app, 80, 20);
    assert!(nine_screen.contains("↳ Queued: steer item 7"));
    assert!(!nine_screen.contains("↳ Queued: steer item 8"));
    assert!(nine_screen.contains("… +2 more queued"));
    assert!(!nine_screen.contains("+1 more queued"));

    // Short viewport (height 10): reserved_rows = transcript(3) + status(1) + input(3) = 7,
    // leaving steering_budget = 3 -> 2 visible items + `+7 more queued`, preserving transcript.
    let short_screen = render_to_string(&app, 80, 10);
    assert!(short_screen.contains("↳ Queued: steer item 1"));
    assert!(short_screen.contains("↳ Queued: steer item 2"));
    assert!(!short_screen.contains("↳ Queued: steer item 3"));
    assert!(short_screen.contains("… +7 more queued"));
    assert!(short_screen.contains("❯ initial"));

    // Ultra-short viewport (height 8): steering_budget = 1 -> overflow-only row (`+9 more queued`).
    let single_row_screen = render_to_string(&app, 80, 8);
    assert!(!single_row_screen.contains("↳ Queued:"));
    assert!(single_row_screen.contains("… +9 more queued"));

    // Zero steering budget (height 7): strip collapses to preserve MIN_TRANSCRIPT_ROWS.
    let zero_budget_screen = render_to_string(&app, 80, 7);
    assert!(!zero_budget_screen.contains("Queued:"));
    assert!(!zero_budget_screen.contains("more queued"));

    // Verify plan_pending_steering never produces overflow_count == 1 across all capacities.
    for max_height in 0..=12u16 {
        for queued_len in 0..=15usize {
            let plan = super::super::chrome::plan_pending_steering(queued_len, max_height);
            if queued_len == 0 || max_height == 0 {
                assert_eq!(plan, None);
            } else {
                let plan = plan.expect("non-empty queue with positive height");
                assert_ne!(
                    plan.overflow_count, 1,
                    "queued_len={queued_len}, max_height={max_height} must never produce +1 more"
                );
                assert_eq!(plan.visible_items + plan.overflow_count, queued_len);
                assert!(plan.height() <= max_height.min(8));
            }
        }
    }
}

#[test]
fn explicit_hints_slot_omits_padding_and_preserves_statusline_gap_when_empty() {
    let mut slot_cfg = TuiConfig {
        show_welcome: false,
        ..TuiConfig::default()
    };
    slot_cfg.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Hints,
        LayoutSlot::Statusline,
    ];
    let mut slot_app = test_app()
        .with_statusline(StatusLineConfig::default())
        .with_tui_config(slot_cfg);
    slot_app.set_statusline_lines(parse_ansi_lines(["statusline-bar"]));
    slot_app.apply_team_event(spawn_subagent_event(
        "worker-1",
        "running",
        TeammateState::Running,
    ));
    let empty_slot_screen = render_to_string(&slot_app, 80, 14);
    assert_eq!(
        find_row(&empty_slot_screen, "worker-1") + 2,
        find_row(&empty_slot_screen, "statusline-bar"),
        "empty LayoutSlot::Hints between task strip and statusline must preserve StatuslineGap:\n{empty_slot_screen}"
    );

    slot_app.submit_user_message("hello".into(), Vec::new());
    activate_dynamic_hint(&mut slot_app, "test.pad.slot", "Explicit slot tip");
    let active_slot_screen = render_to_string(&slot_app, 80, 14);
    let active_tip_y = find_row(&active_slot_screen, "Explicit slot tip");
    assert_eq!(
        find_row(&active_slot_screen, "worker-1") + 1,
        active_tip_y,
        "explicit LayoutSlot::Hints must not add top padding:\n{active_slot_screen}"
    );
    assert_eq!(
        active_tip_y + 1,
        find_row(&active_slot_screen, "statusline-bar"),
        "explicit LayoutSlot::Hints must not add bottom padding:\n{active_slot_screen}"
    );
}

#[test]
fn contextual_hint_badge_fallbacks_handle_reset_bg_and_empty_glyph() {
    let cases = [
        ("none_bg_default_glyph", None, Some("✦"), false, "✦ Tip "),
        (
            "reset_bg_default_glyph",
            Some(Color::Reset),
            Some("✦"),
            false,
            "✦ Tip ",
        ),
        ("none_bg_empty_glyph", None, Some(""), false, "Tip "),
        (
            "none_bg_control_only_glyph",
            None,
            Some("\x1b[31m\r\n"),
            false,
            "Tip ",
        ),
        ("ascii_empty_glyph", None, Some(""), true, "[Tip] "),
        ("ascii_custom_glyph", None, Some("*"), true, "[* Tip] "),
    ];

    for (label, status_bg, tip_glyph, ascii, expected_prefix) in cases {
        let mut cfg = if ascii {
            preset_config("ascii")
        } else {
            TuiConfig::default()
        };
        if let Some(glyph) = tip_glyph {
            cfg.glyphs.tip = glyph.to_owned();
        }
        let mut theme = Theme::default();
        theme.chrome.status_bar.bg = status_bg;
        let mut app = test_app().with_tui_config(cfg).with_theme(theme);
        activate_dynamic_hint(&mut app, "test.badge", "Try /diff");

        let screen = render_to_string(&app, 80, 12);
        let tip_row = screen
            .lines()
            .find(|line| line.contains("Try /diff"))
            .unwrap_or_else(|| panic!("{label}: missing tip row in:\n{screen}"));
        assert!(
            tip_row.trim_start().starts_with(expected_prefix),
            "{label}: expected prefix {expected_prefix:?}, got {tip_row:?}"
        );
    }
}

#[test]
fn render_disabled_hints_omits_contextual_hint_in_default_layout() {
    let mut cfg = TuiConfig::default();
    cfg.hints.enabled = false;
    let mut app = test_app().with_tui_config(cfg);

    activate_dynamic_hint(&mut app, "test.disabled", "Should not render");
    assert!(app.active_hint().is_none());

    let screen = render_to_string(&app, 90, 20);
    assert!(!screen.contains("Should not render"));
    assert!(!screen.contains("✦ Tip"));
    assert!(!screen.contains("[Tip]"));
}

struct QuitHintCase {
    name: &'static str,
    include_hints_slot: bool,
    hints_enabled: bool,
    contextual_tip: Option<&'static str>,
    key_char: char,
    expected_hint: &'static str,
}

#[test]
fn quit_confirm_hint_renders_across_layout_and_hints_configurations() {
    let cases = [
        QuitHintCase {
            name: "with_hints_slot",
            include_hints_slot: true,
            hints_enabled: true,
            contextual_tip: None,
            key_char: 'c',
            expected_hint: "Press Ctrl+C again to exit",
        },
        QuitHintCase {
            name: "with_hints_slot_and_tip",
            include_hints_slot: true,
            hints_enabled: true,
            contextual_tip: Some("Use /help for commands"),
            key_char: 'c',
            expected_hint: "Press Ctrl+C again to exit",
        },
        QuitHintCase {
            name: "with_contextual_hint",
            include_hints_slot: false,
            hints_enabled: true,
            contextual_tip: Some("Use /help for commands"),
            key_char: 'c',
            expected_hint: "Press Ctrl+C again to exit",
        },
        QuitHintCase {
            name: "without_hints_slot",
            include_hints_slot: false,
            hints_enabled: true,
            contextual_tip: None,
            key_char: 'd',
            expected_hint: "Press Ctrl+D again to exit",
        },
        QuitHintCase {
            name: "with_hints_disabled",
            include_hints_slot: false,
            hints_enabled: false,
            contextual_tip: None,
            key_char: 'c',
            expected_hint: "Press Ctrl+C again to exit",
        },
    ];

    for case in &cases {
        assert_quit_notice_case(case);
    }
}

#[test]
fn quit_confirm_notice_surfaces_above_active_error_notices() {
    let mut app = test_app();
    app.mark_plugin_unavailable("tools");

    let before = render_to_string(&app, 80, 12);
    assert!(before.contains("1 plugin unavailable"));

    assert_eq!(app.handle_key(ctrl('c')), None);

    let after = render_to_string(&app, 80, 12);
    assert!(
        after.contains("⚠ Press Ctrl+C again to exit (+1)"),
        "urgent quit confirmation must surface above persistent Error notice in:\n{after}"
    );

    let expire_at = Instant::now() + crate::app::QUIT_CONFIRM_WINDOW + Duration::from_secs(10);
    assert!(app.expire_pending_quit(expire_at));
    assert!(
        !app.prune_expired_notices(expire_at),
        "waiting queued toast must receive its full display window starting at expire_at"
    );
    assert_eq!(
        app.notices().primary().map(|n| n.key.as_str()),
        Some("plugin.unavailable")
    );
    assert_eq!(
        app.notices().next_expiry(),
        Some(expire_at + crate::notices::DEFAULT_TOAST_DURATION)
    );
}

#[test]
fn render_plugin_restart_and_unavailable_status_indicators() {
    let mut app = test_app();

    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Restarting {
        plugin: "tools".into(),
        attempt: 2,
        max_attempts: 3,
    });
    assert!(app.needs_spinner());
    assert!(
        app.notices()
            .get("plugin.restarting.tools")
            .is_some_and(|n| n.spinner)
    );
    let restarting_screen = render_to_string(&app, 80, 14);
    assert!(
        restarting_screen.contains("Restarting plugin tools (attempt 2/3)..."),
        "expected restart notice in:\n{restarting_screen}"
    );
    assert!(
        find_row(
            &restarting_screen,
            "Restarting plugin tools (attempt 2/3)..."
        ) < find_row(&restarting_screen, "Ask anything..."),
        "restart notice should render in NoticeBar above input in:\n{restarting_screen}"
    );
    assert!(!restarting_screen.contains("unavailable"));

    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::RestartCancelled {
        plugin: "tools".into(),
    });
    assert!(!app.needs_spinner());
    let cancelled_screen = render_to_string(&app, 80, 14);
    assert!(
        !cancelled_screen.contains("Restarting plugin tools"),
        "expected cancelled restart indicator to clear in:\n{cancelled_screen}"
    );

    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
        plugin: "tools".into(),
        reason: "process exited with status 1\ndetails".into(),
    });
    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
        plugin: "tools".into(),
        reason: "duplicate notice should be ignored".into(),
    });
    assert!(!app.needs_spinner());
    assert_eq!(app.unavailable_plugin_count(), 1);
    assert_eq!(app.entries().len(), 1);
    let unavailable_one = render_to_string(&app, 100, 14);
    assert!(
        !unavailable_one.contains("Restarting plugin tools"),
        "expected restart indicator to clear in:\n{unavailable_one}"
    );
    assert!(
        unavailable_one.contains("1 plugin unavailable"),
        "expected singular unavailable badge in:\n{unavailable_one}"
    );
    assert!(
        unavailable_one.contains("Plugin `tools` is unavailable (process exited with status 1)"),
        "expected transcript error notice in:\n{unavailable_one}"
    );
    assert!(
        unavailable_one.contains("/plugin reload")
            && unavailable_one.contains("ox.log")
            && unavailable_one.contains("/doctor")
            && unavailable_one.contains("/feedback"),
        "expected recovery guidance in:\n{unavailable_one}"
    );

    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
        plugin: "mcp".into(),
        reason: "handshake timed out".into(),
    });
    assert_eq!(app.unavailable_plugin_count(), 2);
    let unavailable_two = render_to_string(&app, 100, 14);
    assert!(
        unavailable_two.contains("2 plugins unavailable"),
        "expected plural unavailable badge in:\n{unavailable_two}"
    );

    app.replace_plugins(Vec::new());
    assert_eq!(app.unavailable_plugin_count(), 0);
    let recovered = render_to_string(&app, 100, 14);
    assert!(
        !recovered.contains("plugins unavailable") && !recovered.contains("1 plugin unavailable"),
        "expected unavailable badge to clear after reload in:\n{recovered}"
    );
}

#[test]
fn ctrl_c_clears_composer_without_arming_quit_then_arms_on_empty() {
    let mut app = test_app();
    type_text(&mut app, "draft prompt");
    let before = render_to_string(&app, 80, 12);
    assert!(before.contains("draft prompt"));

    assert_eq!(app.handle_key(ctrl('c')), None);

    assert_eq!(app.input(), "");
    let after_clear = render_to_string(&app, 80, 12);
    assert!(
        !after_clear.contains("draft prompt"),
        "expected Ctrl+C to clear input text in:\n{after_clear}"
    );
    assert!(
        !after_clear.contains("Press Ctrl+C again to exit"),
        "expected Ctrl+C not to arm quit hint when clearing non-empty input in:\n{after_clear}"
    );

    assert_eq!(app.handle_key(ctrl('c')), None);
    let after_arm = render_to_string(&app, 80, 12);
    assert!(
        after_arm.contains("Press Ctrl+C again to exit"),
        "expected Ctrl+C quit hint when already empty in:\n{after_arm}"
    );
}

#[test]
fn notice_bar_height_zero_when_empty_right_aligns_above_input_and_truncates_narrow() {
    let mut app = test_app();
    let empty_screen = render_to_string(&app, 80, 12);
    let empty_input_y = find_row(&empty_screen, "Ask anything...");

    app.notices_mut().upsert(
        Notice::new("svc.down", NoticeSeverity::Error, "proxy/db: failed")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );
    app.notices_mut().upsert(
        Notice::new("svc.slow", NoticeSeverity::Warn, "proxy/cache: degraded")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );

    let wide = render_to_string(&app, 80, 12);
    let active_input_y = find_row(&wide, "Ask anything...");
    assert_eq!(
        active_input_y, empty_input_y,
        "NoticeBar above input should claim 1 row from transcript without shifting input"
    );
    let notice_y = find_row(&wide, "proxy/db: failed");
    assert!(
        notice_y < active_input_y,
        "NoticeBar should render above input in:\n{wide}"
    );
    let notice_row = wide.lines().nth(notice_y).expect("notice row");
    assert!(
        notice_row.ends_with("✗ proxy/db: failed · click or /plugin (+1) "),
        "wide NoticeBar should right-align primary notice with 1-col right margin, hint, and (+N), got: {notice_row:?}"
    );
    assert!(
        notice_row.starts_with("   "),
        "wide NoticeBar should leave leading space to the left of right-aligned pill: {notice_row:?}"
    );

    let notice_row_u16 = u16::try_from(notice_y).expect("row fits in u16");
    let hits = app.hit_map().borrow();
    assert_eq!(hits.hit_test(0, notice_row_u16), None);
    assert_eq!(
        hits.hit_test(78, notice_row_u16),
        Some(HitTarget::NoticeBar)
    );
    assert_eq!(hits.hit_test(79, notice_row_u16), None);
    drop(hits);

    let narrow = render_to_string(&app, 24, 12);
    let narrow_y = find_row(&narrow, "✗ ");
    let narrow_row = narrow.lines().nth(narrow_y).expect("narrow notice row");
    assert!(
        !narrow_row.contains("click or /plugin"),
        "narrow NoticeBar should drop action_hint when constrained, got: {narrow_row:?}"
    );
    assert!(
        narrow_row.contains("(+1)"),
        "narrow NoticeBar should preserve (+N) badge when room allows, got: {narrow_row:?}"
    );

    app.notices_mut().remove("svc.slow");
    app.notices_mut().remove("svc.down");
    let cleared = render_to_string(&app, 80, 12);
    assert!(
        !cleared.contains("proxy/db"),
        "clearing notices should collapse NoticeBar to zero height in:\n{cleared}"
    );
}

#[test]
fn notice_bar_colocates_with_activity_indicator_on_wide_and_stacks_below_on_narrow() {
    let mut app = test_app();
    app.submit_user_message("check status".into(), Vec::new());
    app.notices_mut().upsert(
        Notice::new("svc.down", NoticeSeverity::Error, "proxy/db: failed")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );

    let wide = render_to_string(&app, 90, 12);
    let activity_y = find_row(&wide, "Thinking...");
    let notice_y = find_row(&wide, "proxy/db: failed");
    let input_y = find_row(&wide, "Working...");
    assert_eq!(
        activity_y, notice_y,
        "wide terminal should co-locate ActivityIndicator (left) and NoticeBar (right) on one row:\n{wide}"
    );
    assert!(
        notice_y < input_y,
        "co-located row should render above input in:\n{wide}"
    );
    let shared_row = wide.lines().nth(activity_y).expect("shared row");
    assert!(
        shared_row.starts_with("  ⣾ Thinking...")
            && shared_row.contains(")  ")
            && shared_row.ends_with("✗ proxy/db: failed · click or /plugin "),
        "co-located row should separate left activity indicator and right notice pill with 1-col right margin, got: {shared_row:?}"
    );

    let shared_row_u16 = u16::try_from(activity_y).expect("row fits in u16");
    let hits = app.hit_map().borrow();
    assert_eq!(
        hits.hit_test(0, shared_row_u16),
        None,
        "clicking ActivityIndicator must not hit NoticeBar"
    );
    assert_eq!(
        hits.hit_test(88, shared_row_u16),
        Some(HitTarget::NoticeBar),
        "clicking right-aligned NoticeBar pill must hit NoticeBar"
    );
    assert_eq!(hits.hit_test(89, shared_row_u16), None);
    drop(hits);

    let narrow = render_to_string(&app, 48, 12);
    let narrow_notice_y = find_row(&narrow, "proxy/db: failed");
    let narrow_activity_y = find_row(&narrow, "Thinking...");
    let narrow_input_y = find_row(&narrow, "Working...");
    assert!(
        narrow_activity_y < narrow_notice_y && narrow_notice_y < narrow_input_y,
        "narrow terminal should stack ActivityIndicator above NoticeBar above input in:\n{narrow}"
    );
}

#[test]
fn notice_bar_stacks_when_detach_hint_widens_activity_indicator() {
    let detach = DetachHandle::new();
    let _guard = detach.arm_for_test(CancellationToken::new());
    let mut app = test_app();
    app.set_active_detach(Some(detach));
    app.submit_user_message("check status".into(), Vec::new());
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(5)));
    app.notices_mut().upsert(
        Notice::new("svc.down", NoticeSeverity::Error, "proxy/db: failed")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );

    let wide = render_to_string(&app, 110, 12);
    let wide_activity_y = find_row(&wide, "Ctrl+B Ctrl+B background");
    let wide_notice_y = find_row(&wide, "proxy/db: failed");
    assert_eq!(
        wide_activity_y, wide_notice_y,
        "wide terminal should co-locate activity + detach hint with NoticeBar:\n{wide}"
    );

    // 80 columns fits without detach hint, but with detach hint it must stack cleanly.
    let medium = render_to_string(&app, 80, 12);
    let medium_notice_y = find_row(&medium, "proxy/db: failed");
    let medium_activity_y = find_row(&medium, "Ctrl+B Ctrl+B background");
    assert!(
        medium_activity_y < medium_notice_y,
        "medium terminal should stack activity + detach hint above NoticeBar:\n{medium}"
    );
}

#[tokio::test]
async fn replace_plugins_synthesizes_degraded_and_failed_service_notices() {
    let manifest = PluginManifest {
        services: vec![
            PluginServiceStatus {
                name: "healthy".into(),
                state: PluginServiceState::Ready,
                summary: Some("4 tools".into()),
                error: None,
            },
            PluginServiceStatus {
                name: "slow".into(),
                state: PluginServiceState::Degraded,
                summary: Some("reconnecting".into()),
                error: None,
            },
            PluginServiceStatus {
                name: "broken".into(),
                state: PluginServiceState::Failed,
                summary: None,
                error: Some("connection refused\nstack trace".into()),
            },
        ],
        ..PluginManifest::new("gateway", "0.1.0")
    };
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect mock plugin"),
    );

    let mut app = test_app().with_plugins(vec![Arc::clone(&client)]);

    assert_eq!(app.notices().len(), 2);
    assert_eq!(app.notices().get("plugin.service.gateway.healthy"), None);

    let degraded = app
        .notices()
        .get("plugin.service.gateway.slow")
        .expect("degraded service notice");
    assert_eq!(degraded.severity, NoticeSeverity::Warn);
    assert_eq!(degraded.message, "gateway/slow: degraded (reconnecting)");
    assert_eq!(degraded.action_hint.as_deref(), Some("click or /plugin"));

    let failed = app
        .notices()
        .get("plugin.service.gateway.broken")
        .expect("failed service notice");
    assert_eq!(failed.severity, NoticeSeverity::Error);
    assert_eq!(
        failed.message,
        "gateway/broken: failed (connection refused)"
    );
    assert_eq!(failed.action_hint.as_deref(), Some("click or /plugin"));

    let screen = render_to_string(&app, 100, 14);
    assert!(
        screen.contains("✗ gateway/broken: failed (connection refused) · click or /plugin (+1)"),
        "expected failed service notice as primary with (+1) in:\n{screen}"
    );

    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
        plugin: "gateway".into(),
        reason: "crashed".into(),
    });
    assert_eq!(app.notices().get("plugin.service.gateway.slow"), None);
    assert_eq!(app.notices().get("plugin.service.gateway.broken"), None);
    assert_eq!(
        app.notices().primary().map(|n| n.key.as_str()),
        Some("plugin.unavailable")
    );

    app.replace_plugins(Vec::new());
    assert!(app.notices().is_empty());

    client.shutdown().await.expect("shutdown mock plugin");
}

#[test]
fn render_shows_session_mode_badges_and_yolo_high_contrast_warning_and_mode_picker() {
    let mut app = test_app().with_permission_classifier(true);

    let assert_solid_badge = |app: &App, badge: &str| {
        let buf = render_buffer(app, 80, 16);
        let (row_idx, col) = (0..16u16)
            .find_map(|y| {
                let row = row_text(&buf, y);
                (row.contains('─'))
                    .then(|| row.find(badge).map(|byte_idx| (y, row[..byte_idx].width())))
                    .flatten()
            })
            .unwrap_or_else(|| {
                panic!("expected {badge:?} badge on input border in default layout")
            });
        let modifier = buf[(u16::try_from(col).unwrap_or(0), row_idx)].modifier;
        assert!(
            modifier.contains(Modifier::BOLD | Modifier::REVERSED),
            "expected {badge:?} badge to be BOLD | REVERSED, got {modifier:?}"
        );
    };

    app.set_session_mode(SessionMode::Auto);
    assert_solid_badge(&app, " AUTO ");
    let auto_screen = render_to_string(&app, 100, 16);
    assert!(!auto_screen.contains(" PLAN "));
    assert!(!auto_screen.contains("YOLO"));
    assert!(
        auto_screen.contains("Shift+Tab or /mode"),
        "non-YOLO mode notice should include mode-switching hint:\n{auto_screen}"
    );

    app.set_session_mode(SessionMode::Plan);
    assert_solid_badge(&app, " PLAN ");

    app.set_session_mode(SessionMode::Manual);
    assert_solid_badge(&app, " MANUAL ");

    app.set_session_mode(SessionMode::Yolo);
    assert_solid_badge(&app, " ⚠ YOLO ");
    assert_eq!(
        app.notices().primary().map(|notice| notice.severity),
        Some(NoticeSeverity::Danger)
    );
    let buf = render_buffer(&app, 100, 16);
    let yolo_screen = buffer_text(&buf);
    assert!(
        yolo_screen.contains("⚠ YOLO mode active"),
        "YOLO notice should use warning icon matching composer badge:\n{yolo_screen}"
    );
    assert!(
        !yolo_screen.contains("✗ YOLO mode active"),
        "YOLO notice must not use error icon:\n{yolo_screen}"
    );
    let (x, y) = find_text(&buf, "⚠ YOLO mode active");
    for offset in [0, 2] {
        let cell = &buf[(x + offset, y)];
        assert_eq!(cell.style().fg, app.theme().tool.error.fg);
        assert!(cell.modifier.contains(Modifier::BOLD));
        assert!(!cell.modifier.contains(Modifier::REVERSED));
    }
    assert!(yolo_screen.contains("Shift+Tab or /mode"));

    app.open_mode_picker();
    let picker_screen = render_to_string(&app, 80, 20);
    assert!(picker_screen.contains("Session Mode (current: YOLO)"));
    assert!(picker_screen.contains("Auto: permission classifier active"));
    assert!(picker_screen.contains("Run /doctor to inspect active hooks and guard rules."));
    assert!(!picker_screen.contains("Active hooks:"));
    assert!(!picker_screen.contains("Guard rules"));

    let mut config = TuiConfig::default();
    config.input.triggers.command = '!';
    app = app.with_tui_config(config);
    app.keymap_mut()
        .unbind_command(crate::input::keymap::CommandId::CycleSessionMode);
    app.set_session_mode(SessionMode::Manual);
    assert_eq!(
        app.notices()
            .primary()
            .and_then(|notice| notice.action_hint.as_deref()),
        Some("!mode")
    );
}

#[test]
fn render_main_composer_scrolls_vertically_past_max_height_and_adjusts_cursor() {
    let mut cfg = TuiConfig::default();
    cfg.input.max_height = 3;
    let mut app = test_app().with_tui_config(cfg);
    type_text(&mut app, "composer-line-0 ");
    app.attach_bytes(b"img", "image/png", Some("shot.png".into()));
    for idx in 1..8 {
        type_text(&mut app, &format!("\ncomposer-line-{idx}"));
    }

    let (buf, cursor) = render_frame(&app, 80, 16);
    let screen = buffer_text(&buf);
    assert!(
        screen.contains("composer-line-7"),
        "cursor's tail line must be visible in:\n{screen}"
    );
    assert!(
        !screen.contains("composer-line-0"),
        "top line must scroll out of view in:\n{screen}"
    );
    assert!(
        !screen.contains("[◫ Image #1: shot.png]"),
        "inline attachment on scrolled-off top line must not be visible in:\n{screen}"
    );
    let cursor_row_text = row_text(&buf, cursor.y);
    assert!(
        cursor_row_text.contains("composer-line-7"),
        "cursor y={} should land on the active line, got row {cursor_row_text:?}",
        cursor.y
    );

    for _ in 0..app.input().len() {
        app.handle_key(key(KeyCode::Left));
    }
    assert_eq!(app.cursor(), 0);
    let (buf_top, cursor_top) = render_frame(&app, 80, 16);
    let screen_top = buffer_text(&buf_top);
    assert!(
        screen_top.contains("composer-line-0 [◫ Image #1: shot.png]"),
        "moving cursor back to start must show top line with inline attachment in:\n{screen_top}"
    );
    let top_cursor_row_text = row_text(&buf_top, cursor_top.y);
    assert!(
        top_cursor_row_text.contains("composer-line-0"),
        "cursor y={} should land on line 0, got row {top_cursor_row_text:?}",
        cursor_top.y
    );
}

#[test]
fn task_strip_and_chrome_sanitize_untrusted_single_line_fields() {
    let mut cfg = TuiConfig::default();
    cfg.layout
        .slots
        .insert(0, crate::style::config::LayoutSlot::Header);
    cfg.layout.slots.push(LayoutSlot::Hints);
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_cwd(concat!("/work/\x1b[31m", "proj\x1b[0m\tdir"));
    app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
        ox_core::subagent::TeammateSnapshot {
            name: "worker\x1b]0;pwn\x07\t1".into(),
            description: "run checks".into(),
            profile: None,
            model: concat!("test-\x1b[32m", "model\x1b[0m").into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: ox_core::subagent::SpawnLifecycle::OneShot,
            state: ox_core::subagent::TeammateState::Running,
            turns: 1,
            session_id: None,
        },
    ));
    app.submit_user_message("go".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "bash\x1b[31m\ttool\x1b[0m".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.notices_mut().upsert(
        crate::notices::Notice::new(
            "k1",
            crate::notices::NoticeSeverity::Warn,
            "warn\x1b[33m\tmsg\x1b[0m",
        )
        .with_action_hint("hint\x1b]0;x\x07-ok"),
    );
    let (tx, _rx) = ox_core::agent::steering_channel();
    let attachment = attachment_from_bytes(
        b"img",
        "image/png",
        Some("shot\x1b[31m\t1.png".into()),
        1024,
    )
    .expect("encode attachment");
    tx.send(
        SteeringMessage::new("steer\x1b]0;title with spaces\x07\ttext", vec![attachment]),
        SteeringMode::Queue,
    )
    .expect("queue steering");
    app.set_active_steering(Some(tx));
    activate_dynamic_hint(
        &mut app,
        "test.sanitize",
        concat!("tip\x1b[35m", "\tclean\x1b[0m\x07-ok"),
    );
    app.attach_bytes(b"img", "image/png", Some("chip\x1b[31m\t1.png".into()));

    let screen = render_to_string(&app, 120, 20);

    assert!(
        !screen.chars().any(|c| c.is_control() && c != '\n'),
        "main chrome and task strip must not emit control chars:\n{screen}"
    );
    assert!(
        screen.contains("/work/proj    dir"),
        "sanitized header cwd expected in:\n{screen}"
    );
    assert!(
        screen.contains("worker    1 · test-model"),
        "sanitized task row expected in:\n{screen}"
    );
    assert!(
        screen.contains("Running bash    tool..."),
        "sanitized activity label expected in:\n{screen}"
    );
    assert!(
        screen.contains("  ⣾ bash    tool") && !screen.contains("[31m"),
        "sanitized tool-call header expected without ANSI fragments in:\n{screen}"
    );
    assert!(
        screen.contains("warn    msg"),
        "sanitized notice message expected in:\n{screen}"
    );
    assert!(
        screen.contains("hint-ok"),
        "sanitized notice hint expected in:\n{screen}"
    );
    assert!(
        screen.contains("Queued: steer text [◫ Image #1: shot 1.png]"),
        "sanitized steering row expected in:\n{screen}"
    );
    assert!(
        screen.contains("[◫ Image #2: chip 1.png]"),
        "sanitized inline attachment token expected in:\n{screen}"
    );
    assert!(
        screen.contains("tip    clean-ok") && !screen.contains("[35m"),
        "sanitized contextual hint expected without ANSI fragments in:\n{screen}"
    );
}

#[test]
fn startup_plugin_loading_hides_transient_manual_badge_until_loaded_or_user_selected() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_session_mode(SessionMode::Manual);
    app.begin_plugin_load(PluginLoadKind::Startup);

    let during_startup = render_to_string(&app, 90, 14);
    assert!(
        !during_startup.contains(" MANUAL "),
        "transient startup Manual mode must not render MANUAL badge while loading plugins:\n{during_startup}"
    );
    assert_eq!(app.visible_session_mode(), None);

    _ = app.finish_plugin_load();
    let after_startup = render_to_string(&app, 90, 14);
    let header_line = after_startup.lines().next().expect("header row");
    assert!(
        !header_line.contains(" MANUAL "),
        "header omits mode badge when composer border is visible:\n{after_startup}"
    );
    assert_eq!(
        after_startup.matches(" MANUAL ").count(),
        1,
        "after startup finishes in Manual mode, composer border should show MANUAL once:\n{after_startup}"
    );
    assert_eq!(app.visible_session_mode(), Some(SessionMode::Manual));

    // Reloading plugins after startup must not hide MANUAL.
    app.begin_plugin_load(PluginLoadKind::Reload);
    let during_reload = render_to_string(&app, 90, 14);
    assert_eq!(
        during_reload.matches(" MANUAL ").count(),
        1,
        "plugin reload must keep MANUAL visible on composer border:\n{during_reload}"
    );
    _ = app.finish_plugin_load();

    // User-selected Manual mode during startup must still display MANUAL.
    app.begin_plugin_load(PluginLoadKind::Startup);
    app.handle_key(shift(KeyCode::BackTab));
    app.set_session_mode(SessionMode::Manual);
    let user_selected = render_to_string(&app, 90, 14);
    assert!(
        user_selected.contains(" MANUAL "),
        "explicit user mode selection during startup must display MANUAL:\n{user_selected}"
    );
    _ = app.finish_plugin_load();

    // Borderless composer falls back to showing the mode badge in the header.
    let mut borderless_cfg = TuiConfig::default();
    borderless_cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    borderless_cfg.input.border = InputBorderStyle::None;
    let borderless_app = test_app()
        .with_tui_config(borderless_cfg)
        .with_session_mode(SessionMode::Manual);
    let borderless_screen = render_to_string(&borderless_app, 90, 14);
    let borderless_header = borderless_screen.lines().next().expect("header row");
    assert!(
        borderless_header.contains(" MANUAL "),
        "header shows mode badge when composer border is None:\n{borderless_screen}"
    );
    assert_eq!(
        borderless_screen.matches(" MANUAL ").count(),
        1,
        "borderless composer should render mode badge only in header:\n{borderless_screen}"
    );

    // Header-only layout (no Input slot) falls back to showing the mode badge in the header even
    // when input.border is TopBottom.
    let mut no_input_cfg = TuiConfig::default();
    no_input_cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Statusline,
    ];
    let no_input_app = test_app()
        .with_tui_config(no_input_cfg)
        .with_session_mode(SessionMode::Manual);
    let no_input_screen = render_to_string(&no_input_app, 90, 14);
    let no_input_header = no_input_screen.lines().next().expect("header row");
    assert!(
        no_input_header.contains(" MANUAL "),
        "header shows mode badge when layout omits Input slot:\n{no_input_screen}"
    );
    assert_eq!(
        no_input_screen.matches(" MANUAL ").count(),
        1,
        "layout without Input slot should render mode badge once in header:\n{no_input_screen}"
    );
}

#[test]
fn notice_bar_truncates_message_before_dropping_action_hint_and_leaves_right_margin() {
    let mut app = test_app();
    app.notices_mut().upsert(
        Notice::new(
            "svc.down",
            NoticeSeverity::Error,
            "proxy/very-long-service-name: connection refused",
        )
        .with_action(NoticeAction::OpenPluginStatus)
        .with_action_hint("click or /plugins")
        .queued(),
    );
    app.notices_mut()
        .upsert(Notice::new("svc.slow", NoticeSeverity::Warn, "proxy/cache: degraded").queued());

    // At 46 cols (45 usable after 1-col right margin): prefix(2) + hint(20) + extra(5) = 27,
    // leaving 18 cols (>= 12) for the truncated message while preserving hint + (+1).
    let constrained = render_to_string(&app, 46, 12);
    let notice_y = find_row(&constrained, "✗ ");
    let notice_row = constrained.lines().nth(notice_y).expect("notice row");
    assert!(
        notice_row.contains('…')
            && notice_row.contains("· click or /plugins")
            && notice_row.ends_with("(+1) "),
        "constrained NoticeBar should truncate message with ellipsis while keeping hint, (+1), and 1-col right margin, got: {notice_row:?}"
    );

    // At 24 cols, hint no longer fits with 12-col message budget, so fall back to dropping hint.
    let tiny = render_to_string(&app, 24, 12);
    let tiny_y = find_row(&tiny, "✗ ");
    let tiny_row = tiny.lines().nth(tiny_y).expect("tiny notice row");
    assert!(
        !tiny_row.contains("click or /plugins") && tiny_row.ends_with("(+1) "),
        "very narrow NoticeBar should drop hint while keeping (+1) and 1-col right margin, got: {tiny_row:?}"
    );
}

#[test]
fn render_composer_styles_inline_attachment_and_paste_tokens_and_aligns_cursor() {
    let mut cfg = TuiConfig::default();
    cfg.input.prompt = "> ".to_owned();
    cfg.input.border = InputBorderStyle::TopBottom;
    cfg.input.min_height = 1;
    cfg.input.max_height = 5;
    let mut app = test_app().with_tui_config(cfg);

    let long_paste = (1..=10)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    type_text(&mut app, "Compare ");
    app.attach_bytes(b"png", "image/png", Some("shot.png".into()));
    type_text(&mut app, " with ");
    app.handle_paste(long_paste);
    type_text(&mut app, " end");

    let (buf, cursor) = super::render_frame(&app, 80, 12);
    let body_style = app.theme().message.user_body;
    let att_style = app.theme().message.user_prefix;
    let chip_bg = app.theme().markdown.inline_code.bg;
    let row_y = (0..12u16)
        .find(|&y| crate::test_support::row_text(&buf, y).contains("[◫ Image #1: shot.png]"))
        .expect("composer row with inline tokens");
    let row = crate::test_support::row_text(&buf, row_y);

    let display_col_in = |text: &str, needle: &str| {
        let byte_idx = text.find(needle).expect("needle in row");
        u16::try_from(unicode_width::UnicodeWidthStr::width(&text[..byte_idx])).expect("col")
    };
    let plain_col = display_col_in(&row, "Compare");
    let att_col = display_col_in(&row, "[◫ Image #1: shot.png]");
    let paste_col = display_col_in(&row, "[◫ File #2: pasted-1.txt]");

    assert_eq!(Some(buf[(plain_col, row_y)].fg), body_style.fg);
    for col in [att_col, paste_col] {
        assert_eq!(Some(buf[(col, row_y)].fg), att_style.fg);
        assert_eq!(buf[(col, row_y)].modifier, att_style.add_modifier);
        if let Some(bg) = chip_bg {
            assert_eq!(buf[(col, row_y)].bg, bg);
        }
    }

    let expected_end_x = u16::try_from(unicode_width::UnicodeWidthStr::width(
        format!("> {}", app.input()).as_str(),
    ))
    .expect("x");
    assert_eq!(cursor, Position::new(expected_end_x, row_y));

    for _ in 0..4 {
        app.handle_key(key(KeyCode::Left));
    }
    let (_, after_paste_cursor) = super::render_frame(&app, 80, 12);
    let paste_w = u16::try_from(unicode_width::UnicodeWidthStr::width(
        "[◫ File #2: pasted-1.txt]",
    ))
    .expect("len");
    assert_eq!(
        after_paste_cursor,
        Position::new(paste_col + paste_w, row_y)
    );

    app.handle_key(key(KeyCode::Left));
    let (_, before_paste_cursor) = super::render_frame(&app, 80, 12);
    assert_eq!(before_paste_cursor, Position::new(paste_col, row_y));

    let (wrapped_buf, wrapped_cursor) = super::render_frame(&app, 30, 12);
    let wrapped_paste_row = (0..12u16)
        .find(|&y| crate::test_support::row_text(&wrapped_buf, y).contains("[◫ File"))
        .expect("wrapped row with paste token start");
    let wrapped_paste_col = display_col_in(
        &crate::test_support::row_text(&wrapped_buf, wrapped_paste_row),
        "[◫ File",
    );
    let wrapped_tail_row = (0..12u16)
        .find(|&y| crate::test_support::row_text(&wrapped_buf, y).contains("txt]"))
        .expect("wrapped row with paste token tail");
    let wrapped_tail_col = display_col_in(
        &crate::test_support::row_text(&wrapped_buf, wrapped_tail_row),
        "txt]",
    );
    assert_eq!(
        Some(wrapped_buf[(wrapped_paste_col, wrapped_paste_row)].fg),
        att_style.fg
    );
    assert_eq!(
        wrapped_buf[(wrapped_paste_col, wrapped_paste_row)].modifier,
        att_style.add_modifier
    );
    assert_eq!(
        Some(wrapped_buf[(wrapped_tail_col, wrapped_tail_row)].fg),
        att_style.fg
    );
    assert_eq!(
        wrapped_cursor,
        Position::new(wrapped_paste_col, wrapped_paste_row)
    );
}

#[test]
fn render_pending_steering_strip_preserves_interleaved_text_and_attachment_order() {
    let png =
        attachment_from_bytes(b"png", "image/png", Some("a.png".into()), 1024).expect("encode png");
    let pdf = attachment_from_bytes(b"pdf", "application/pdf", Some("b.pdf".into()), 1024)
        .expect("encode pdf");

    let mut app = test_app();
    app.submit_user_message("initial".into(), Vec::new());
    app.set_turn_started_at(None);
    let (tx, _rx) = steering_channel();
    tx.send(
        SteeringMessage::blocks(vec![
            ox_core::message::ContentBlock::Text {
                text: "Compare".into(),
                citations: Vec::new(),
            },
            png,
            ox_core::message::ContentBlock::Text {
                text: "against".into(),
                citations: Vec::new(),
            },
            pdf,
        ]),
        SteeringMode::Queue,
    )
    .expect("queue interleaved steering");
    app.set_active_steering(Some(tx));

    let screen = render_to_string(&app, 90, 14);
    assert!(
        screen.contains("↳ Queued: Compare [◫ Image #1: a.png] against [◫ PDF #2: b.pdf]"),
        "expected ordered interleaved steering row in:\n{screen}"
    );
}

#[test]
fn pending_steering_styles_attachment_chips_and_truncates_narrow_rows() {
    let png = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("diagram.png".into()),
        source: AttachmentSource::Base64 {
            data: "AAAA".into(),
        },
    };
    let pdf = ContentBlock::Attachment {
        media_type: "application/pdf".into(),
        filename: Some("report.pdf".into()),
        source: AttachmentSource::Base64 {
            data: "BBBB".into(),
        },
    };

    for (preset, expected_chip) in [
        ("default", "[◫ Image #1: diagram.png]"),
        ("nerd", "[\u{f03e} Image #1: diagram.png]"),
        ("ascii", "[Image #1: diagram.png]"),
    ] {
        let mut app = test_app().with_tui_config(preset_config(preset));
        app.submit_user_message("busy".into(), Vec::new());
        app.set_turn_started_at(None);
        let (tx, _rx) = steering_channel();
        tx.send(
            SteeringMessage::new("Check", vec![png.clone(), pdf.clone()]),
            SteeringMode::Queue,
        )
        .expect("queue steering");
        app.set_active_steering(Some(tx));

        let buf = render_buffer(&app, 90, 14);
        let screen = buffer_text(&buf);
        assert!(
            screen.contains(expected_chip),
            "preset={preset}: expected chip in steering row:\n{screen}"
        );
        let row = u16::try_from(find_row(&screen, expected_chip)).expect("row fits in u16");
        let prefix_col = (0..buf.area.width)
            .find(|&x| buf[(x, row)].symbol() == "Q")
            .expect("Queued label");
        let chip_col = (0..buf.area.width)
            .find(|&x| buf[(x, row)].symbol() == "[")
            .expect("chip start");
        assert_cell_style(
            &buf[(prefix_col, row)],
            app.theme().chrome.muted,
            preset,
            "steering text",
        );
        assert_cell_style(
            &buf[(chip_col, row)],
            app.theme().attachment_chip_style(),
            preset,
            "steering chip",
        );

        let narrow_buf = render_buffer(&app, 28, 14);
        let narrow_screen = buffer_text(&narrow_buf);
        let narrow_row =
            u16::try_from(find_row(&narrow_screen, "Queued:")).expect("narrow queued row");
        let narrow_line = row_text(&narrow_buf, narrow_row);
        let narrow_trimmed = narrow_line.trim_end();
        let expected_ellipsis = if preset == "ascii" { "..." } else { "…" };
        assert!(
            narrow_trimmed.ends_with(expected_ellipsis) && !narrow_trimmed.contains("report.pdf"),
            "preset={preset}: narrow steering row must truncate with ellipsis and omit second chip: {narrow_trimmed:?}"
        );
        let narrow_chip_col = (0..narrow_buf.area.width)
            .find(|&x| narrow_buf[(x, narrow_row)].symbol() == "[")
            .expect("truncated chip start");
        let ellipsis_col = (0..narrow_buf.area.width)
            .rfind(|&x| narrow_buf[(x, narrow_row)].symbol() != " ")
            .expect("trailing ellipsis cell");
        assert_cell_style(
            &narrow_buf[(narrow_chip_col, narrow_row)],
            app.theme().attachment_chip_style(),
            preset,
            "narrow truncated chip",
        );
        assert_cell_style(
            &narrow_buf[(ellipsis_col, narrow_row)],
            app.theme().chrome.muted,
            preset,
            "narrow truncation ellipsis",
        );
    }
}

#[test]
fn system_status_row_prevents_transcript_jump_across_idle_busy_notice_and_overlay() {
    let mut app = test_app()
        .with_statusline(StatusLineConfig::default())
        .with_messages(vec![
            Message::user("first question"),
            Message::assistant(indoc! {"
                line 1
                line 2
                line 3
                line 4
                line 5
                line 6
                line 7
                line 8"
            }),
        ]);
    app.set_statusline_lines(parse_ansi_lines([TEST_MODEL]));

    // Idle: permanent 1-row SystemStatusRow renders blank above input.
    let idle = render_to_string(&app, 90, 16);
    let idle_vp = app.viewport_height();
    let idle_line8_y = find_row(&idle, "line 8");

    // Notice only: transcript viewport and line positions do not shift.
    app.notices_mut().upsert(
        Notice::new("svc.down", NoticeSeverity::Error, "proxy/db: failed")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );
    let with_notice = render_to_string(&app, 90, 16);
    assert_eq!(app.viewport_height(), idle_vp);
    assert_eq!(find_row(&with_notice, "line 8"), idle_line8_y);

    // Floating completion popup: transcript viewport does not shrink, Clear occludes underlying
    // text, and HitMap gives completion rows priority over occluded transcript.
    _ = app.handle_key(key('/'));
    assert!(app.active_trigger().is_some());
    let completion_buf = render_buffer(&app, 90, 16);
    assert_eq!(app.viewport_height(), idle_vp);
    assert!(
        !buffer_text(&completion_buf).contains("line 8"),
        "Clear must occlude transcript text behind floating completion popup"
    );
    let completion_y = u16::try_from(idle_line8_y).expect("row fits in u16");
    assert!(
        matches!(
            app.hit_map().borrow().hit_test(4, completion_y),
            Some(HitTarget::CompletionRow(_))
        ),
        "floating completion popup must win hit-testing over transcript"
    );
    _ = app.handle_key(key(KeyCode::Esc));

    // Floating overlay: transcript viewport does not shrink, Clear occludes underlying text,
    // and HitMap gives floating overlay priority over occluded transcript.
    app.open_overlay(Overlay::confirm("Clear", "Discard history?"));
    let overlay_buf = render_buffer(&app, 90, 16);
    assert_eq!(app.viewport_height(), idle_vp);
    let (top_y, bottom_y) = super::rounded_box_bounds(&overlay_buf, "floating confirm");
    assert!(
        !buffer_text(&overlay_buf).contains("line 8"),
        "Clear must occlude transcript text behind floating overlay"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(4, top_y),
        Some(HitTarget::OverlaySurface),
        "floating overlay border must win hit-testing over transcript"
    );
    assert!(bottom_y > top_y);
    _ = app.handle_key(key(KeyCode::Esc));

    // Busy states (CoLocated with notice, then ActivityOnly after notice clears): permanent
    // 1-row SystemStatusRow keeps transcript viewport height identical to idle.
    app.submit_user_message("follow-up".into(), Vec::new());
    let colocated = render_to_string(&app, 90, 16);
    assert_eq!(app.viewport_height(), idle_vp);
    assert!(colocated.contains("Thinking..."));
    assert!(colocated.contains("proxy/db: failed"));

    _ = app.notices_mut().remove("svc.down");
    let activity_only = render_to_string(&app, 90, 16);
    assert_eq!(app.viewport_height(), idle_vp);
    assert!(activity_only.contains("Thinking..."));
}

#[test]
fn statusline_gap_separates_task_strip_from_statusline_and_collapses_when_cramped() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    app.set_statusline_lines(parse_ansi_lines([TEST_MODEL]));
    app.apply_team_event(spawn_subagent_event(
        "worker-1",
        "running checks",
        TeammateState::Running,
    ));

    // Roomy viewport: 1-row blank StatuslineGap between task strip and statusline.
    let roomy = render_to_string(&app, 80, 14);
    let task_y = find_row(&roomy, "worker-1");
    let status_y = find_row(&roomy, TEST_MODEL);
    assert_eq!(
        task_y + 2,
        status_y,
        "expected 1-row StatuslineGap between task strip and statusline:\n{roomy}"
    );
    assert!(
        roomy
            .lines()
            .nth(task_y + 1)
            .expect("gap row")
            .trim()
            .is_empty(),
        "StatuslineGap row must be blank:\n{roomy}"
    );

    // Cramped viewport (height 9: transcript(3) + system_status(1) + input(3) + task(1) +
    // statusline(1) = 9 -> no spare row for StatuslineGap).
    let cramped = render_to_string(&app, 80, 9);
    let cramped_task_y = find_row(&cramped, "worker-1");
    let cramped_status_y = find_row(&cramped, TEST_MODEL);
    assert_eq!(
        cramped_task_y + 1,
        cramped_status_y,
        "cramped viewport must collapse StatuslineGap:\n{cramped}"
    );
}

#[test]
fn statusline_gap_omitted_when_statusline_does_not_follow_task_strip() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Statusline,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
    ];
    let mut app = test_app()
        .with_statusline(StatusLineConfig::default())
        .with_tui_config(cfg);
    app.set_statusline_lines(parse_ansi_lines([TEST_MODEL]));
    app.apply_team_event(spawn_subagent_event(
        "worker-1",
        "running checks",
        TeammateState::Running,
    ));

    let screen = render_to_string(&app, 80, 14);
    assert_eq!(
        find_row(&screen, TEST_MODEL),
        0,
        "statusline at top must not get a stray leading StatuslineGap:\n{screen}"
    );
}

#[test]
fn floating_overlays_and_completion_adapt_to_custom_layout_slot_orders() {
    // Header placed below Input must not collapse floating overlays above Input.
    let mut header_bottom_cfg = TuiConfig::default();
    header_bottom_cfg.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Header,
    ];
    let mut app_header_bottom = test_app().with_tui_config(header_bottom_cfg);
    app_header_bottom.open_overlay(Overlay::confirm("Clear", "Discard history?"));
    let buf = render_buffer(&app_header_bottom, 80, 16);
    let (top_y, bottom_y) = super::rounded_box_bounds(&buf, "header below input");
    assert_eq!(bottom_y - top_y + 1, 5);
    assert!(buffer_text(&buf).contains("Discard history?"));

    // Input placed at the top falls back to anchoring overlays and completion popups below Input.
    let mut input_top_cfg = TuiConfig::default();
    input_top_cfg.layout.slots = vec![LayoutSlot::Input, LayoutSlot::Transcript];
    let mut app_input_top = test_app().with_tui_config(input_top_cfg);
    app_input_top.open_overlay(Overlay::confirm("Clear", "Discard history?"));
    let overlay_buf = render_buffer(&app_input_top, 80, 16);
    let (ov_top_y, ov_bottom_y) = super::rounded_box_bounds(&overlay_buf, "input at top overlay");
    assert!(
        ov_top_y >= 4,
        "overlay must anchor below top input (rows 1..4), got top_y={ov_top_y}"
    );
    assert_eq!(ov_bottom_y - ov_top_y + 1, 5);
    assert!(buffer_text(&overlay_buf).contains("Discard history?"));
    assert!(
        row_text(&overlay_buf, ov_top_y - 1).trim().is_empty(),
        "below-input overlay must clear the 1-row gap below input"
    );
    assert_eq!(
        app_input_top.hit_map().borrow().hit_test(0, ov_top_y - 1),
        Some(HitTarget::OverlaySurface),
        "below-input overlay must occlude the 1-row gap below input in the hit map"
    );

    _ = app_input_top.handle_key(key(KeyCode::Esc));
    _ = app_input_top.handle_key(key('/'));
    assert!(app_input_top.active_trigger().is_some());
    let popup_text = render_to_string(&app_input_top, 80, 16);
    assert!(
        find_row(&popup_text, "/archive") >= 4,
        "completion popup must render below top input:\n{popup_text}"
    );
}

#[test]
fn floating_panel_occludes_gap_row_above_input_visually_and_in_hit_map() {
    let mut app = test_app();
    app.notices_mut().upsert(Notice::new(
        "test.occlude",
        NoticeSeverity::Warn,
        "Background notice behind overlay",
    ));

    let base_buf = render_buffer(&app, 80, 14);
    let (nx, ny) = find_text(&base_buf, "⚠ Background notice behind overlay");
    assert_eq!(
        app.hit_map().borrow().hit_test(nx, ny),
        Some(HitTarget::NoticeBar)
    );

    app.open_overlay(Overlay::confirm("Quit", "Exit now?"));
    let overlay_buf = render_buffer(&app, 80, 14);
    let gap_row = row_text(&overlay_buf, ny);

    assert!(
        gap_row.trim().is_empty(),
        "floating panel gap row above input must clear underlying chrome: {gap_row:?}"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(nx, ny),
        Some(HitTarget::OverlaySurface),
        "floating panel gap row must occlude underlying NoticeBar hit target"
    );
}

#[test]
fn pending_steering_hint_uses_dismiss_overlay_and_falls_back_to_steer_interrupt() {
    let setup = |app: &mut App| {
        app.submit_user_message("initial".into(), Vec::new());
        app.set_turn_started_at(None);
        let (tx, _rx) = steering_channel();
        tx.send(SteeringMessage::text("follow up"), SteeringMode::Queue)
            .expect("queue steering");
        app.set_active_steering(Some(tx));
    };
    let queued_row_text = |app: &App| {
        let buf = render_buffer(app, 80, 14);
        let (_, y) = find_text(&buf, "↳ Queued: follow up");
        row_text(&buf, y)
    };

    let mut default_app = test_app().with_keyboard_enhancement(true);
    setup(&mut default_app);
    let default_buf = render_buffer(&default_app, 80, 14);
    let (_, default_y) = find_text(&default_buf, "Thinking...");
    let (_, queued_y) = find_text(&default_buf, "↳ Queued: follow up");
    assert!(!row_text(&default_buf, default_y).contains("Esc send now"));
    assert!(
        row_text(&default_buf, queued_y)
            .trim_end()
            .ends_with("Esc send now")
    );
    assert_eq!(queued_y, default_y + 1);

    // Drafting switches the hint to steer-interrupt, preferring Alt+Enter without enhancement.
    type_text(&mut default_app, "draft");
    default_app.set_keyboard_enhancement(false);
    let plain_draft_row = queued_row_text(&default_app);
    assert!(
        plain_draft_row.trim_end().ends_with("Alt+Enter send now"),
        "expected Alt+Enter send now in {plain_draft_row:?}"
    );
    default_app.set_keyboard_enhancement(true);
    let enhanced_draft_row = queued_row_text(&default_app);
    assert!(
        enhanced_draft_row
            .trim_end()
            .ends_with("Ctrl+Enter send now"),
        "expected Ctrl+Enter send now in {enhanced_draft_row:?}"
    );

    // Read-only sessions hide the send-now hint.
    let mut read_only_app = test_app().with_read_only(true);
    setup(&mut read_only_app);
    assert!(!render_to_string(&read_only_app, 80, 14).contains("send now"));

    let custom_cases = [
        (
            toml::toml! { "dismiss-overlay" = "f5" },
            true,
            Some("F5 send now"),
        ),
        (
            toml::toml! { "dismiss-overlay" = [] },
            true,
            Some("Ctrl+Enter send now"),
        ),
        (
            toml::toml! { "dismiss-overlay" = [] },
            false,
            Some("Alt+Enter send now"),
        ),
        (
            toml::toml! {
                "dismiss-overlay" = []
                "steer-interrupt" = "ctrl+enter"
            },
            false,
            Some("Ctrl+Enter send now"),
        ),
        (
            toml::toml! {
                "dismiss-overlay" = []
                "steer-interrupt" = []
            },
            true,
            None,
        ),
    ];
    for (table, keyboard_enhancement, expected_hint) in custom_cases {
        let cfg = crate::input::keymap::parse_keybindings_table(table)
            .expect("custom keybindings should parse");
        let keymap = crate::input::keymap::Keymap::from_config(&cfg).expect("custom keymap");
        let mut custom_app = test_app()
            .with_keymap(keymap)
            .with_keyboard_enhancement(keyboard_enhancement);
        setup(&mut custom_app);
        let row = queued_row_text(&custom_app);
        match expected_hint {
            Some(hint) => assert!(
                row.trim_end().ends_with(hint),
                "expected `{hint}` in {row:?}"
            ),
            None => assert!(
                !row.contains("send now"),
                "expected no send-now hint when both actions are unbound: {row:?}"
            ),
        }
    }
}

#[test]
fn pending_steering_multi_row_pins_hint_to_last_row_and_preserves_chip_style() {
    let png = attachment_from_bytes(
        b"\x89PNG\r\n\x1a\nfake",
        "image/png",
        Some("shot.png".into()),
        1024,
    )
    .expect("encode png");

    let mut app = test_app();
    app.submit_user_message("initial".into(), Vec::new());
    app.set_turn_started_at(None);
    let (tx, _rx) = steering_channel();
    tx.send(
        SteeringMessage::text("first queued row gets full rail width without reservation"),
        SteeringMode::Queue,
    )
    .expect("queue first");
    tx.send(
        SteeringMessage::blocks(vec![
            png,
            ContentBlock::Text {
                text: "and trailing overflow text that must truncate cleanly".into(),
                citations: Vec::new(),
            },
        ]),
        SteeringMode::Queue,
    )
    .expect("queue second");
    app.set_active_steering(Some(tx));

    let buf = render_buffer(&app, 70, 14);
    let screen = buffer_text(&buf);
    let (_, act_y) = find_text(&buf, "Thinking...");
    let (_, first_y) = find_text(
        &buf,
        "↳ Queued: first queued row gets full rail width without reservation",
    );
    let (chip_x, second_y) = find_text(&buf, "[◫ Image #1: shot.png]");
    let (hint_x, hint_y) = find_text(&buf, "Esc send now");
    let input_y = u16::try_from(find_row(&screen, "MANUAL")).expect("row fits u16");

    assert_eq!(first_y, act_y + 1);
    assert_eq!(second_y, first_y + 1);
    assert_eq!(hint_y, second_y, "hint must pin to the last steering row");
    assert_eq!(
        second_y + 1,
        input_y,
        "last steering row sits flush above input"
    );
    assert!(
        !row_text(&buf, first_y).contains("Esc send now"),
        "earlier steering row must not carry the bottom-rail hint"
    );
    assert!(
        row_text(&buf, second_y).contains('…'),
        "long last steering row must truncate to fit the inline hint"
    );
    assert!(
        chip_x + display_width_u16("[◫ Image #1: shot.png]") + 2 <= hint_x,
        "attachment chip and inline hint must not overlap"
    );
    assert_cell_style(
        &buf[(chip_x, second_y)],
        app.theme().attachment_chip_style(),
        "truncated last steering row",
        "attachment chip",
    );
}

#[test]
fn wide_notice_stacks_below_pending_steering_with_notice_bar_hit() {
    let mut app = test_app();
    app.submit_user_message("initial".into(), Vec::new());
    app.set_turn_started_at(None);
    let (tx, _rx) = steering_channel();
    tx.send(SteeringMessage::text("queued one"), SteeringMode::Queue)
        .expect("queue one");
    tx.send(SteeringMessage::text("queued two"), SteeringMode::Queue)
        .expect("queue two");
    app.set_active_steering(Some(tx));
    app.notices_mut().upsert(Notice::new(
        "test.wide",
        NoticeSeverity::Warn,
        "Wide plugin warning that forces a dedicated footer",
    ));

    let buf = render_buffer(&app, 46, 16);
    let screen = buffer_text(&buf);
    let (_, act_y) = find_text(&buf, "Thinking...");
    let (_, q1_y) = find_text(&buf, "↳ Queued: queued one");
    let (_, q2_y) = find_text(&buf, "↳ Queued: queued two");
    let (nx, ny) = find_text(&buf, "⚠ Wide plugin");
    let input_y = u16::try_from(find_row(&screen, "MANUAL")).expect("row fits u16");

    assert_eq!(q1_y, act_y + 1);
    assert_eq!(q2_y, q1_y + 1);
    assert_eq!(
        ny,
        q2_y + 1,
        "wide notice must stack below pending steering"
    );
    assert_eq!(
        ny + 1,
        input_y,
        "dedicated notice footer must sit flush above input"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(nx, ny),
        Some(HitTarget::NoticeBar)
    );

    // Tight height budget reduces steering rows by 1 so MIN_TRANSCRIPT_ROWS is preserved.
    let tight_buf = render_buffer(&app, 46, 9);
    let tight_screen = buffer_text(&tight_buf);
    let (_, tight_ny) = find_text(&tight_buf, "⚠ Wide plugin");
    let tight_input_y = u16::try_from(find_row(&tight_screen, "MANUAL")).expect("row fits u16");
    assert_eq!(tight_ny + 1, tight_input_y);
    assert!(
        tight_screen.contains("Thinking...") && tight_screen.contains("… +2 more queued"),
        "tight height should keep activity and collapse steering into overflow summary:\n{tight_screen}"
    );
    assert!(
        !tight_screen.contains("↳ Queued: queued one") && !tight_screen.contains("queued two"),
        "tight height should omit individual steering rows:\n{tight_screen}"
    );
    assert!(
        app.viewport_height() >= 3,
        "dedicated notice row must preserve MIN_TRANSCRIPT_ROWS, got {}",
        app.viewport_height()
    );
}

#[test]
fn esc_promotes_queued_steering_only_when_busy_empty_without_overlay() {
    let mut app = test_app();
    app.submit_user_message("initial".into(), Vec::new());
    let (tx, mut rx) = steering_channel();
    tx.send(SteeringMessage::text("queued item"), SteeringMode::Queue)
        .expect("queue steering");
    app.set_active_steering(Some(tx.clone()));

    // Open overlay takes priority over promoting queued steering.
    app.open_overlay(Overlay::confirm("Confirm", "Proceed?"));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
    assert_eq!(
        tx.snapshot_user(),
        vec![(SteeringMessage::text("queued item"), SteeringMode::Queue)]
    );

    // Non-empty composer does not promote or submit draft on Esc.
    type_text(&mut app, "draft in progress");
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.input(), "draft in progress");
    assert_eq!(
        tx.snapshot_user(),
        vec![(SteeringMessage::text("queued item"), SteeringMode::Queue)]
    );

    // Clearing composer and pressing Esc promotes queued steering without arming Esc Esc.
    assert_eq!(app.handle_key(ctrl('u')), None);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(
        !app.has_pending_chord(),
        "Esc promoting steering must not arm Esc Esc"
    );
    assert_eq!(
        rx.try_recv(),
        Some((
            SteeringMessage::text("queued item"),
            SteeringMode::Interrupt
        ))
    );

    // Ctrl+Enter on an empty composer also promotes queued steering.
    tx.send(SteeringMessage::text("queued again"), SteeringMode::Queue)
        .expect("re-queue steering");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(
        rx.try_recv(),
        Some((
            SteeringMessage::text("queued again"),
            SteeringMode::Interrupt
        ))
    );

    // Alt+Enter with a draft still interrupts and submits the draft immediately.
    type_text(&mut app, "urgent steer");
    let alt_enter_action = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert!(matches!(
        alt_enter_action,
        Some(crate::app::AppAction::Steer {
            mode: SteeringMode::Interrupt,
            ..
        })
    ));

    // Ctrl+C hard-cancels and restores queued steering to the composer without sending.
    let (cancel_tx, mut cancel_rx) = steering_channel();
    cancel_tx
        .send(SteeringMessage::text("restore me"), SteeringMode::Queue)
        .expect("queue steering for cancel");
    app.set_active_steering(Some(cancel_tx));
    assert_eq!(
        app.handle_key(ctrl('c')),
        Some(crate::app::AppAction::InterruptTurn)
    );
    assert_eq!(app.input(), "restore me");
    assert_eq!(cancel_rx.try_recv(), None);

    // Peer-mail-only queue leaves peer mail untouched and still arms Esc pending_chord.
    let mut peer_app = test_app();
    peer_app.submit_user_message("initial".into(), Vec::new());
    let (peer_tx, mut peer_rx) = steering_channel();
    peer_tx
        .send(SteeringMessage::peer_mail("from peer"), SteeringMode::Queue)
        .expect("queue peer mail");
    peer_app.set_active_steering(Some(peer_tx));
    assert_eq!(peer_app.handle_key(key(KeyCode::Esc)), None);
    assert!(
        peer_app.has_pending_chord(),
        "Esc with only peer mail queued should arm Esc Esc"
    );
    assert_eq!(
        peer_rx.try_recv(),
        Some((SteeringMessage::peer_mail("from peer"), SteeringMode::Queue))
    );
}

#[test]
fn danger_notice_renders_bold_error_fg_without_reversed_or_special_key() {
    let mut app = test_app();
    app.notices_mut().upsert(Notice::new(
        "custom.danger",
        NoticeSeverity::Danger,
        "destructive action armed",
    ));

    let buf = render_buffer(&app, 100, 14);
    let (x, y) = find_text(&buf, "⚠ destructive action armed");
    let cell = &buf[(x, y)];
    assert_eq!(cell.style().fg, app.theme().tool.error.fg);
    assert!(cell.modifier.contains(Modifier::BOLD));
    assert!(!cell.modifier.contains(Modifier::REVERSED));
}

#[test]
fn shell_composer_mode_renders_badges_accents_placeholders_cursor_and_esc_clears_empty_prefix() {
    let mut app = test_app();
    let theme = app.theme().clone();

    // Typing `!` enters context-injecting shell mode with SHELL badge and running accent.
    app.handle_key(key(KeyCode::Char('!')));
    let (buf, cursor) = render_frame(&app, 80, 12);
    let screen = buffer_text(&buf);
    assert!(screen.contains(" SHELL "), "screen:\n{screen}");
    assert!(
        screen.contains("Run shell command (output added to context)..."),
        "screen:\n{screen}"
    );
    let (badge_x, badge_y) = find_text(&buf, " SHELL ");
    assert_eq!(buf[(badge_x, badge_y)].style().fg, theme.tool.running.fg);
    assert!(
        buf[(badge_x, badge_y)]
            .modifier
            .contains(Modifier::REVERSED)
    );
    assert_eq!(cursor.x, 2, "cursor should sit right after `! `");

    // Typing a second `!` switches to local shell mode with SHELL · LOCAL badge and title accent.
    app.handle_key(key(KeyCode::Char('!')));
    let (buf, cursor) = render_frame(&app, 80, 12);
    let screen = buffer_text(&buf);
    assert!(screen.contains(" SHELL · LOCAL "), "screen:\n{screen}");
    assert!(
        screen.contains("Run local shell command (not added to context)..."),
        "screen:\n{screen}"
    );
    let (local_x, local_y) = find_text(&buf, " SHELL · LOCAL ");
    assert_eq!(buf[(local_x, local_y)].style().fg, theme.overlay.title.fg);
    assert_eq!(cursor.x, 3, "cursor should sit right after `!! `");

    // Pressing Esc while idle with empty shell body clears the prefix back to prompt mode.
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.input(), "");

    // Pressing Esc when a shell command body is present does NOT clear the draft.
    app.set_input("!ls".to_owned());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.input(), "!ls");

    // Navigation commands clamp to body_offset so the cursor never enters the hidden trigger
    // prefix. Backspace at body_offset steps `!!` to `!` and then to "".
    app.set_input("!!ls".to_owned());
    app.handle_key(key(KeyCode::Home));
    assert_eq!(app.cursor(), 2);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.cursor(), 2);
    app.handle_key(ctrl('a'));
    assert_eq!(app.cursor(), 2);
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
    assert_eq!(app.cursor(), 2);
    app.handle_key(key(KeyCode::Char('x')));
    assert_eq!(app.input(), "!!xls");
    app.handle_key(key(KeyCode::Home));
    assert_eq!(app.cursor(), 2);
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.input(), "!xls");
    assert_eq!(app.cursor(), 1);
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.input(), "xls");
    assert_eq!(app.cursor(), 0);

    // Cursor placement inside a non-empty shell body with leading whitespace.
    app.set_input("  !git".to_owned());
    app.handle_key(key(KeyCode::Left));
    let (buf, cursor) = render_frame(&app, 80, 12);
    let screen = buffer_text(&buf);
    assert!(screen.contains("! git"), "screen:\n{screen}");
    assert_eq!(
        cursor.x, 4,
        "cursor before `t` in `  !git` should sit at col 4 (`! gi|t`)"
    );

    // Inline attachment tokens inside shell mode rebase spans by body_offset.
    app.set_input("!".to_owned());
    app.attach_bytes(&[1, 2, 3], "image/png", Some("shot.png".into()));
    let (att_buf, _) = render_frame(&app, 80, 12);
    let (tok_x, tok_y) = find_text(&att_buf, "Image #1: shot.png");
    assert_eq!(
        att_buf[(tok_x, tok_y)].style().fg,
        theme.message.user_prefix.fg,
        "inline attachment token in shell mode must keep attachment styling after offset rebase"
    );

    // Pressing Esc while busy with `!` does not swallow turn handling or clear the draft.
    app.submit_user_message("busy".into(), Vec::new());
    app.set_input("!".to_owned());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.input(), "!");

    // ASCII preset uses ` SHELL | LOCAL ` separator.
    let ascii_table = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg =
        resolve_tui_config(None, Some(&ascii_table), &toml::Table::new()).expect("resolve ascii");
    let mut ascii_app = test_app().with_tui_config(ascii_cfg);
    ascii_app.set_input("!!".to_owned());
    let ascii_screen = render_to_string(&ascii_app, 80, 12);
    assert!(
        ascii_screen.contains(" SHELL | LOCAL "),
        "ascii screen:\n{ascii_screen}"
    );
}

#[test]
fn system_status_gap_breathes_in_normal_density_without_jumping_between_idle_and_busy() {
    let overflow_body = (1..=12)
        .map(|i| format!("transcript-line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut app = test_app();
    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(overflow_body.clone()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    let idle_buf = render_buffer(&app, 80, 14);
    let (_, idle_last_y) = find_text(&idle_buf, "transcript-line-12");
    let (_, idle_prompt_y) = find_text(&idle_buf, "❯ Ask anything");

    // Transition to busy without adding new entries by emitting a tool spinner state.
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    let busy_buf = render_buffer(&app, 80, 14);
    let (_, busy_activity_y) = find_text(&busy_buf, "Running read...");
    let (_, busy_prompt_y) = find_text(&busy_buf, "❯ Working...");

    assert_eq!(
        idle_last_y,
        busy_activity_y - 2,
        "last transcript line should sit 1 breathing row above SystemStatusRow in Normal density"
    );
    assert_eq!(idle_prompt_y, busy_prompt_y);
    assert!(
        row_text(&busy_buf, busy_activity_y - 1).trim().is_empty(),
        "1-row breathing gap should sit immediately above SystemStatusRow in Normal density"
    );

    // Compact density omits the breathing gap, placing the last transcript line directly above
    // SystemStatusRow.
    let mut compact_cfg = TuiConfig::default();
    compact_cfg.chrome.density = Density::Compact;
    let mut compact_app = test_app().with_tui_config(compact_cfg);
    compact_app.submit_user_message("hello".into(), Vec::new());
    compact_app.apply_agent_event(AgentEvent::TextDelta(overflow_body));
    compact_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    let compact_buf = render_buffer(&compact_app, 80, 14);
    let (_, compact_last_y) = find_text(&compact_buf, "transcript-line-12");
    assert_eq!(
        compact_last_y,
        busy_activity_y - 1,
        "Compact density must omit the breathing gap and place the last transcript line directly above SystemStatusRow"
    );
}

fn preset_config(name: &str) -> TuiConfig {
    let table = load_builtin_tui_preset(name).expect("load built-in preset");
    resolve_tui_config(None, Some(&table), &toml::Table::new()).expect("resolve built-in preset")
}

fn activate_dynamic_hint(app: &mut App, id: &str, text: &str) {
    app.hint_engine_mut().push_dynamic(id, text, 100);
    app.evaluate_hints();
}

fn find_row(screen: &str, needle: &str) -> usize {
    screen
        .lines()
        .position(|row| row.contains(needle))
        .unwrap_or_else(|| panic!("expected row containing {needle:?} in:\n{screen}"))
}

fn assert_spinner_frames(cfg: TuiConfig, prompt: &str, elapsed_secs: u64, frames: &[&str]) {
    let mut app = test_app().with_tui_config(cfg);
    app.submit_user_message(prompt.into(), Vec::new());
    app.set_turn_started_at(
        app.task_clock_now()
            .checked_sub(Duration::from_secs(elapsed_secs)),
    );

    for expected_frame in frames {
        let screen = render_to_string(&app, 80, 14);
        let expected = format!("{expected_frame} Thinking... ({elapsed_secs}s)");
        assert!(
            screen.contains(&expected),
            "expected `{expected}` in:\n{screen}"
        );
        app.tick_spinner();
    }
}

fn assert_quit_notice_case(case: &QuitHintCase) {
    let mut cfg = TuiConfig::default();
    cfg.hints.enabled = case.hints_enabled;
    if case.include_hints_slot {
        cfg.layout.slots = vec![
            LayoutSlot::Transcript,
            LayoutSlot::Input,
            LayoutSlot::Statusline,
            LayoutSlot::Hints,
        ];
    } else {
        cfg.layout.slots.retain(|&slot| slot != LayoutSlot::Hints);
    }

    let mut app = test_app().with_tui_config(cfg);
    if let Some(tip) = case.contextual_tip {
        activate_dynamic_hint(&mut app, "custom", tip);
    }

    let before = render_to_string(&app, 80, 12);
    if let Some(tip) = case.contextual_tip {
        assert!(
            before.contains(tip),
            "{}: contextual tip should render before quit-confirm in:\n{before}",
            case.name
        );
    }

    assert_eq!(app.handle_key(ctrl(case.key_char)), None, "{}", case.name);
    assert!(
        app.notices().get("quit.pending").is_some(),
        "{}: quit confirm should register quit.pending notice",
        case.name
    );

    let after = render_to_string(&app, 80, 12);
    assert_eq!(
        after.matches(case.expected_hint).count(),
        1,
        "{}: expected single quit notice in:\n{after}",
        case.name
    );
    let notice_y = find_row(&after, case.expected_hint);
    let input_y = find_row(&after, "Ask anything...");
    assert!(
        notice_y < input_y,
        "{}: quit notice should render in NoticeBar above input in:\n{after}",
        case.name
    );
    if let Some(tip) = case.contextual_tip {
        if case.include_hints_slot {
            assert!(
                after.contains(tip),
                "{}: hints slot tip should remain visible during quit notice in:\n{after}",
                case.name
            );
            assert!(
                find_row(&after, tip) > input_y,
                "{}: hints slot tip should stay below input in:\n{after}",
                case.name
            );
        } else {
            assert!(
                !after.contains(tip),
                "{}: quit notice should supersede SystemStatusRow tip in:\n{after}",
                case.name
            );
            assert!(
                app.active_hint().is_some(),
                "{}: active tip should remain retained while superseded by quit notice",
                case.name
            );
        }
    }
}

#[test]
fn notice_bar_renders_accent_severity_with_elapsed_suffix_and_truncation_cascade() {
    let base = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(base + Duration::from_secs(30)));
    app.notices_mut().upsert_at(
        Notice::new(
            "plugin.notice.goal.loop",
            NoticeSeverity::Accent,
            "Goal loop active",
        )
        .with_started_at(Some(base))
        .with_action_hint("click to dismiss"),
        base,
    );

    let wide = render_buffer(&app, 80, 12);
    let wide_text = buffer_text(&wide);
    let notice_y = find_row(&wide_text, "Goal loop active");
    let notice_row = wide_text.lines().nth(notice_y).expect("notice row");
    assert!(
        notice_row.ends_with("◆ Goal loop active (30s) · click to dismiss "),
        "wide accent notice should show Unicode glyph, message, elapsed suffix, and hint: {notice_row:?}"
    );
    let glyph_x = notice_row
        .chars()
        .position(|ch| ch == '◆')
        .expect("accent glyph column");
    let glyph_cell = &wide[(
        u16::try_from(glyph_x).expect("col fits"),
        u16::try_from(notice_y).expect("row fits"),
    )];
    assert_eq!(
        glyph_cell.fg,
        app.theme().chrome.accent.fg.expect("accent fg")
    );
    let elapsed_x = notice_row.find("(30s)").expect("elapsed column");
    let elapsed_cell = &wide[(
        u16::try_from(elapsed_x).expect("col fits"),
        u16::try_from(notice_y).expect("row fits"),
    )];
    assert_eq!(
        elapsed_cell.fg,
        app.theme().chrome.muted.fg.expect("muted fg")
    );

    // Advance elapsed time to 2m15s and verify formatting.
    app.set_task_clock_override(Some(base + Duration::from_secs(135)));
    let later = render_to_string(&app, 80, 12);
    assert!(
        later.contains("◆ Goal loop active (2m15s)"),
        "elapsed suffix should format minutes and seconds: {later}"
    );

    // Medium width drops action_hint before elapsed_text.
    let medium = render_to_string(&app, 32, 12);
    let medium_y = find_row(&medium, "◆ ");
    let medium_row = medium.lines().nth(medium_y).expect("medium row");
    assert!(
        !medium_row.contains("click to dismiss"),
        "medium width should drop hint before elapsed: {medium_row:?}"
    );
    assert!(
        medium_row.contains("(2m15s)"),
        "medium width should retain elapsed suffix: {medium_row:?}"
    );

    // Narrow width drops elapsed_text when message would squeeze below minimum columns.
    let narrow = render_to_string(&app, 12, 12);
    let narrow_y = find_row(&narrow, "◆ ");
    let narrow_row = narrow.lines().nth(narrow_y).expect("narrow row");
    assert!(
        !narrow_row.contains("(2m15s)"),
        "narrow width should drop elapsed suffix to preserve message: {narrow_row:?}"
    );

    // Multi-notice tight width drops elapsed_text before the (+N) badge.
    app.notices_mut().upsert_at(
        Notice::new(
            "plugin.notice.schedule.timer",
            NoticeSeverity::Info,
            "timer",
        ),
        base,
    );
    let multi_tight = render_to_string(&app, 16, 12);
    let multi_y = find_row(&multi_tight, "◆ ");
    let multi_row = multi_tight.lines().nth(multi_y).expect("multi tight row");
    assert!(
        !multi_row.contains("(2m15s)"),
        "tight multi-notice width should drop elapsed before (+1): {multi_row:?}"
    );
    assert!(
        multi_row.contains("(+1)"),
        "tight multi-notice width should retain (+1) badge: {multi_row:?}"
    );
}

#[test]
fn notice_bar_accent_ascii_spinner_and_theme_fallback() {
    let base = Instant::now();
    let mut app = test_app().with_tui_config(preset_config("ascii"));
    app.set_task_clock_override(Some(base + Duration::from_secs(135)));
    app.notices_mut().upsert_at(
        Notice::new(
            "plugin.notice.goal.loop",
            NoticeSeverity::Accent,
            "Goal loop active",
        )
        .with_started_at(Some(base)),
        base,
    );

    let ascii_screen = render_to_string(&app, 80, 12);
    assert!(
        ascii_screen.contains("* Goal loop active (2m15s)"),
        "ASCII mode should render `*` for Accent notice: {ascii_screen}"
    );

    // Spinning Accent notice uses accent style for the spinner indicator.
    app.notices_mut().upsert_at(
        Notice::new(
            "plugin.notice.goal.loop",
            NoticeSeverity::Accent,
            "Goal loop active",
        )
        .with_spinner(true)
        .with_started_at(Some(base)),
        base,
    );
    let spin_buf = render_buffer(&app, 80, 12);
    let spin_text = buffer_text(&spin_buf);
    let spin_y = find_row(&spin_text, "Goal loop active");
    let spin_row = spin_text.lines().nth(spin_y).expect("spin row");
    let spin_x = spin_row
        .find("Goal loop active")
        .expect("message start")
        .saturating_sub(2);
    let spin_cell = &spin_buf[(
        u16::try_from(spin_x).expect("col fits"),
        u16::try_from(spin_y).expect("row fits"),
    )];
    assert_eq!(
        spin_cell.fg,
        app.theme().chrome.accent.fg.expect("accent fg")
    );

    // Custom theme omitting chrome.accent falls back to overlay.title.
    let mut fallback_theme = app.theme().clone();
    fallback_theme.chrome.accent = ratatui::style::Style::default();
    app = app.with_theme(fallback_theme);
    let fallback_buf = render_buffer(&app, 80, 12);
    let fallback_text = buffer_text(&fallback_buf);
    let fb_y = find_row(&fallback_text, "Goal loop active");
    let fb_row = fallback_text.lines().nth(fb_y).expect("fallback row");
    let fb_x = fb_row.find("Goal loop active").expect("fallback msg col");
    let fb_cell = &fallback_buf[(
        u16::try_from(fb_x).expect("col fits"),
        u16::try_from(fb_y).expect("row fits"),
    )];
    assert_eq!(fb_cell.fg, app.theme().overlay.title.fg.expect("title fg"));
}

const JUMP_PILL: &str = " ↓ Back to bottom ";

fn display_width_u16(text: &str) -> u16 {
    u16::try_from(text.width()).expect("display width fits u16")
}

fn app_with_scrollable_history() -> App {
    let mut app = test_app();
    for idx in 0..12 {
        app.submit_user_message(format!("turn {idx}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(format!("reply {idx}")));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }
    app
}

#[test]
fn jump_pill_centers_on_system_status_row_with_activity_and_idle_without_shifting() {
    let mut app = app_with_scrollable_history();
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let idle_buf = render_buffer(&app, 80, 16);
    let pill_w = display_width_u16(JUMP_PILL);
    let expected_x = (80 - pill_w) / 2;
    let (idle_col, idle_row) = find_text(&idle_buf, JUMP_PILL);
    let idle_screen = buffer_text(&idle_buf);
    let input_top_rule_y = u16::try_from(
        idle_screen
            .lines()
            .position(|line| {
                line.trim_end_matches(" MANUAL ")
                    .chars()
                    .all(|ch| ch == '─')
                    && line.chars().count() == 80
            })
            .expect("input top border row"),
    )
    .expect("row fits u16");

    assert_eq!(idle_col, expected_x, "idle pill should center on 80 cols");
    assert_eq!(
        idle_row + 1,
        input_top_rule_y,
        "idle pill should sit on SystemStatusRow directly above input"
    );

    app.submit_user_message("next turn".into(), Vec::new());
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(4)));
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let busy_buf = render_buffer(&app, 80, 16);
    let (busy_col, busy_row) = find_text(&busy_buf, JUMP_PILL);
    let (thinking_col, thinking_row) = find_text(&busy_buf, "Thinking...");

    assert_eq!(
        (busy_col, busy_row),
        (idle_col, idle_row),
        "pill coordinates must stay identical when Thinking... starts"
    );
    assert_eq!(
        busy_row, thinking_row,
        "pill must share SystemStatusRow with Thinking..."
    );

    let hits = app.hit_map().borrow();
    assert_eq!(
        hits.hit_test(busy_col + 1, busy_row),
        Some(HitTarget::JumpToBottom),
        "clicking centered pill should hit JumpToBottom"
    );
    assert_eq!(
        hits.hit_test(thinking_col, thinking_row),
        None,
        "clicking Thinking... must not hit JumpToBottom"
    );
}

#[test]
fn jump_pill_clamps_right_when_activity_and_detach_hint_cross_center() {
    let detach = DetachHandle::new();
    let _guard = detach.arm_for_test(CancellationToken::new());
    let mut app = app_with_scrollable_history();
    app.set_active_detach(Some(detach));
    app.submit_user_message("run build".into(), Vec::new());
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(5)));
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let buf = render_buffer(&app, 80, 16);
    let pill_w = display_width_u16(JUMP_PILL);
    let (pill_col, pill_row) = find_text(&buf, JUMP_PILL);
    let (hint_col, hint_row) = find_text(&buf, "Ctrl+B Ctrl+B background");
    let hint_end = hint_col + display_width_u16("Ctrl+B Ctrl+B background");

    assert_eq!(
        pill_row, hint_row,
        "clamped pill should stay on SystemStatusRow beside detach hint"
    );
    assert!(
        pill_col >= hint_end + 2,
        "clamped pill must keep >= 2 cols gap from detach hint ({pill_col} < {hint_end} + 2)"
    );
    assert!(
        pill_col + pill_w < 80,
        "clamped pill must keep >= 1 col right margin ({pill_col} + {pill_w} >= 80)"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(pill_col + 1, pill_row),
        Some(HitTarget::JumpToBottom)
    );
}

#[test]
fn jump_pill_clamps_left_beside_notice_only_and_coexists_with_notice_hit_target() {
    let mut app = app_with_scrollable_history();
    app.notices_mut().upsert(
        Notice::new("svc.down", NoticeSeverity::Error, "proxy/db: failed")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let buf = render_buffer(&app, 80, 16);
    let pill_w = display_width_u16(JUMP_PILL);
    let (pill_col, pill_row) = find_text(&buf, JUMP_PILL);
    let (notice_col, notice_row) = find_text(&buf, "✗ proxy/db: failed");

    assert_eq!(
        pill_row, notice_row,
        "NoticeOnly layout should keep jump pill on SystemStatusRow beside notice"
    );
    assert!(
        pill_col < (80 - pill_w) / 2,
        "right-aligned notice crossing center should clamp pill left of center ({pill_col})"
    );
    assert!(pill_col >= 2, "clamped pill must respect left chrome rail");
    assert!(
        pill_col + pill_w + 2 <= notice_col,
        "clamped pill must keep >= 2 cols gap before notice ({pill_col} + {pill_w} + 2 > {notice_col})"
    );

    let hits = app.hit_map().borrow();
    assert_eq!(
        hits.hit_test(pill_col + 1, pill_row),
        Some(HitTarget::JumpToBottom),
        "clicking left-clamped pill should hit JumpToBottom"
    );
    assert_eq!(
        hits.hit_test(notice_col + 2, notice_row),
        Some(HitTarget::NoticeBar),
        "clicking right-aligned notice on shared row should hit NoticeBar"
    );
}

#[test]
fn jump_pill_shares_wide_colocated_row_and_falls_back_on_crowded_colocated_row() {
    let mut app = app_with_scrollable_history();
    app.submit_user_message("check status".into(), Vec::new());
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(12)));
    app.notices_mut().upsert(
        Notice::new("svc.down", NoticeSeverity::Error, "proxy/db: failed")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let pill_w = display_width_u16(JUMP_PILL);

    let wide_buf = render_buffer(&app, 120, 16);
    let (wide_act_col, wide_act_row) = find_text(&wide_buf, "Thinking... (12s)");
    let (wide_pill_col, wide_pill_row) = find_text(&wide_buf, JUMP_PILL);
    let (wide_notice_col, wide_notice_row) = find_text(&wide_buf, "✗ proxy/db: failed");
    let wide_act_end = wide_act_col + display_width_u16("Thinking... (12s)");

    assert_eq!(wide_act_row, wide_notice_row);
    assert_eq!(
        wide_pill_row, wide_act_row,
        "wide CoLocated row should fit activity, centered pill, and notice together"
    );
    assert_eq!(wide_pill_col, (120 - pill_w) / 2);
    assert!(wide_pill_col >= wide_act_end + 2);
    assert!(wide_pill_col + pill_w + 2 <= wide_notice_col);

    let crowded_buf = render_buffer(&app, 80, 16);
    let (_, crowded_act_row) = find_text(&crowded_buf, "Thinking... (12s)");
    let (_, crowded_notice_row) = find_text(&crowded_buf, "✗ proxy/db: failed");
    let (crowded_pill_col, crowded_pill_row) = find_text(&crowded_buf, JUMP_PILL);

    assert_eq!(
        crowded_act_row, crowded_notice_row,
        "80 cols should remain CoLocated for activity and notice"
    );
    assert!(
        crowded_pill_row < crowded_act_row,
        "crowded CoLocated row should fall back to transcript overlay above SystemStatusRow"
    );
    assert_eq!(
        crowded_pill_col,
        80 - pill_w - 1,
        "Tier 3 fallback should right-align on transcript_area with 1-col right margin"
    );
    assert_eq!(
        app.hit_map()
            .borrow()
            .hit_test(crowded_pill_col + 1, crowded_pill_row),
        Some(HitTarget::JumpToBottom)
    );
}

#[test]
fn jump_pill_falls_back_on_narrow_terminal_and_places_on_stacked_notice_row() {
    let mut narrow_app = app_with_scrollable_history();
    narrow_app.submit_user_message("check status".into(), Vec::new());
    narrow_app.set_turn_started_at(
        narrow_app
            .task_clock_now()
            .checked_sub(Duration::from_secs(5)),
    );
    narrow_app.handle_key(key(KeyCode::PageUp));
    assert!(narrow_app.scroll() > 0);

    let pill_w = display_width_u16(JUMP_PILL);

    let narrow_buf = render_buffer(&narrow_app, 36, 16);
    let (_, narrow_act_row) = find_text(&narrow_buf, "Thinking... (5s)");
    let (narrow_pill_col, narrow_pill_row) = find_text(&narrow_buf, JUMP_PILL);

    assert!(
        narrow_pill_row < narrow_act_row,
        "narrow 36-col terminal should fall back to transcript overlay above SystemStatusRow"
    );
    assert_eq!(narrow_pill_col, 36 - pill_w - 1);

    narrow_app.notices_mut().upsert(
        Notice::new("svc.down", NoticeSeverity::Error, "proxy/db: failed")
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
    );

    let stacked_buf = render_buffer(&narrow_app, 48, 16);
    let (_, stacked_notice_row) = find_text(&stacked_buf, "proxy/db: failed");
    let (_, stacked_act_row) = find_text(&stacked_buf, "Thinking... (5s)");
    let (stacked_pill_col, stacked_pill_row) = find_text(&stacked_buf, JUMP_PILL);

    assert_eq!(
        stacked_act_row + 1,
        stacked_notice_row,
        "48 cols should place activity on row 0 above dedicated notice row 1"
    );
    assert!(
        stacked_pill_row < stacked_act_row,
        "crowded dedicated notice row should fall back jump pill to transcript overlay"
    );
    assert_eq!(stacked_pill_col, 48 - pill_w - 1);

    // When a dedicated notice row still leaves room on its left, jump pill co-locates on row 1.
    narrow_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_jump".into(),
        name: "inspect_workspace".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    narrow_app.notices_mut().remove("svc.down");
    narrow_app.notices_mut().upsert(Notice::new(
        "svc.short",
        NoticeSeverity::Warn,
        "Plugin warning",
    ));
    let roomy_buf = render_buffer(&narrow_app, 42, 16);
    let (short_notice_col, short_notice_row) = find_text(&roomy_buf, "⚠ Plugin warning");
    let (_, short_act_row) = find_text(&roomy_buf, "Running inspect_workspace...");
    let unread_pill = " ↓ 1 new message ";
    let (roomy_pill_col, roomy_pill_row) = find_text(&roomy_buf, unread_pill);
    assert_eq!(short_act_row + 1, short_notice_row);
    assert_eq!(roomy_pill_row, short_notice_row);
    assert!(roomy_pill_col + display_width_u16(unread_pill) + 2 <= short_notice_col);
}

#[test]
fn pending_steering_colocates_jump_pill_and_hint_and_falls_back_when_crowded() {
    let mut app = app_with_scrollable_history();
    app.submit_user_message("check status".into(), Vec::new());
    app.set_turn_started_at(None);
    let (tx, _rx) = steering_channel();
    tx.send(SteeringMessage::text("short item"), SteeringMode::Queue)
        .expect("queue steering");
    app.set_active_steering(Some(tx.clone()));
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let pill_w = display_width_u16(JUMP_PILL);
    let wide_buf = render_buffer(&app, 100, 16);
    let (q_x, q_y) = find_text(&wide_buf, "↳ Queued: short item");
    let (pill_x, pill_y) = find_text(&wide_buf, JUMP_PILL);
    let (hint_x, hint_y) = find_text(&wide_buf, "Esc send now");
    let q_end = q_x + display_width_u16("↳ Queued: short item");

    assert_eq!(
        pill_y, q_y,
        "wide viewport should place jump pill on bottom steering row"
    );
    assert_eq!(hint_y, q_y);
    assert!(pill_x >= q_end + 2);
    assert!(pill_x + pill_w + 2 <= hint_x);
    assert_eq!(
        app.hit_map().borrow().hit_test(pill_x + 1, pill_y),
        Some(HitTarget::JumpToBottom)
    );

    // Crowded viewport falls back jump pill to transcript overlay while keeping hint on bottom row.
    let crowded_buf = render_buffer(&app, 48, 16);
    let (_, act_y) = find_text(&crowded_buf, "Thinking...");
    let (_, crowded_q_y) = find_text(&crowded_buf, "↳ Queued: short item");
    let (_, crowded_hint_y) = find_text(&crowded_buf, "Esc send now");
    let (crowded_pill_x, crowded_pill_y) = find_text(&crowded_buf, JUMP_PILL);

    assert_eq!(crowded_hint_y, crowded_q_y);
    assert!(
        crowded_pill_y < act_y,
        "crowded bottom steering row should fall back jump pill to transcript overlay"
    );
    assert_eq!(crowded_pill_x, 48 - pill_w - 1);
}

#[test]
fn render_composer_ghost_text_inline_truncates_cjk_with_zero_layout_shift() {
    let mut app = test_app();
    app.push_history_entry("cargo test --workspace");
    app.push_history_entry("你好世界测试完成");

    type_text(&mut app, "cargo ");
    assert_eq!(app.ghost_suffix(), Some("test --workspace"));

    let (buf_with_ghost, cursor_with_ghost) = render_frame(&app, 40, 12);
    let (input_x, input_y) = find_text(&buf_with_ghost, "cargo ");
    let (ghost_x, ghost_y) = find_text(&buf_with_ghost, "test --workspace");
    assert_eq!(ghost_y, input_y);
    assert_eq!(ghost_x, input_x + 6);
    assert_cell_style(
        &buf_with_ghost[(ghost_x, ghost_y)],
        app.theme().chrome.muted,
        "ghost_text",
        "suffix",
    );

    // Dismissing ghost text must keep the exact same composer row and cursor position.
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.ghost_suffix(), None);
    let (buf_without_ghost, cursor_without_ghost) = render_frame(&app, 40, 12);
    assert_eq!(cursor_with_ghost, cursor_without_ghost);
    assert_eq!(find_text(&buf_without_ghost, "cargo "), (input_x, input_y));

    // Narrow viewport with wide CJK ghost text truncates cleanly to remaining width without
    // wrapping or shifting composer height.
    app.set_input(String::new());
    type_text(&mut app, "你好");
    assert_eq!(app.ghost_suffix(), Some("世界测试完成"));
    let (narrow_buf, narrow_cursor) = render_frame(&app, 10, 12);
    let row = row_text(&narrow_buf, narrow_cursor.y);
    assert!(
        row.contains("你好世…"),
        "expected exact truncated CJK ghost text in row: {row:?}"
    );
    assert!(!row.contains("完成"));

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.ghost_suffix(), None);
    let (narrow_baseline_buf, narrow_baseline_cursor) = render_frame(&app, 10, 12);
    assert_eq!(narrow_cursor, narrow_baseline_cursor);
    let baseline_row = row_text(&narrow_baseline_buf, narrow_baseline_cursor.y);
    assert!(baseline_row.contains("你好"));
    assert!(!baseline_row.contains('世'));

    // Unfocused composer (overlay open) suppresses ghost text rendering while keeping the draft.
    app.set_input(String::new());
    type_text(&mut app, "你好");
    assert_eq!(app.ghost_suffix(), Some("世界测试完成"));
    app.open_help_overlay(None);
    let overlay_text = buffer_text(&render_buffer(&app, 40, 12));
    assert!(overlay_text.contains("你好"));
    assert!(!overlay_text.contains('世'));
}
