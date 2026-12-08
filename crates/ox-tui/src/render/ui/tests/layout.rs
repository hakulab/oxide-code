use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ratatui::layout::Position;

use super::{key, render_to_string, render_with_cursor, type_text};
use crate::app::{App, SubagentState, SubagentStatus};
use crate::input::overlay::Overlay;
use crate::render::statusline::{StatusLineConfig, StatusLineStyle, StatusSegment};
use crate::style::config::{
    GlyphFrames, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiConfig,
    load_builtin_tui_preset,
};

fn preset_config(name: &str) -> TuiConfig {
    let mut cfg = TuiConfig::default();
    let patch = load_builtin_tui_preset(name).expect("load built-in preset");
    cfg.apply(&patch);
    cfg
}

fn find_row(screen: &str, needle: &str) -> usize {
    screen
        .lines()
        .position(|row| row.contains(needle))
        .unwrap_or_else(|| panic!("expected row containing {needle:?} in:\n{screen}"))
}

fn activate_dynamic_hint(app: &mut App, id: &str, text: &str) {
    app.hint_engine_mut().push_dynamic(id, text, 100);
    app.evaluate_hints();
}

#[test]
fn render_shows_borderless_transcript_prompt_placeholder_and_status_bar() {
    let app = App::new("gemini-4-hydrogen");
    let (screen, cursor) = render_with_cursor(&app, 90, 12);

    assert!(screen.contains("Type a prompt below"));
    assert!(screen.contains("❯ Ask anything... (/help)"));
    assert!(screen.contains("gemini-4-hydrogen"));
    assert!(screen.contains("◐ 0k"));
    assert_eq!(cursor.x, 2);
}

#[test]
fn render_layout_slot_combinations() {
    use LayoutSlot::{Header, Hints, Input, Statusline, Transcript};
    type SlotCase<'a> = (&'a str, &'a [LayoutSlot], Option<&'a str>, Option<&'a str>);

    let cases: &[SlotCase<'_>] = &[
        (
            "default slots render transcript, input, and bottom statusline",
            &[Transcript, Input, Statusline],
            None,
            None,
        ),
        (
            "header without cwd renders model-only header",
            &[Header, Transcript, Input],
            None,
            Some("ox · gemini-4-hydrogen"),
        ),
        (
            "header with cwd and hints render alongside default slots",
            &[Header, Transcript, Input, Statusline, Hints],
            Some("/home/u/src/app"),
            Some("ox · gemini-4-hydrogen · /home/u/src/app"),
        ),
        (
            "top statusline renders on first row",
            &[Statusline, Transcript, Input],
            None,
            None,
        ),
        ("empty layout slots render blank screen", &[], None, None),
        (
            "omitting statusline renders transcript and input",
            &[Transcript, Input],
            None,
            None,
        ),
        (
            "omitting transcript renders input and statusline",
            &[Input, Statusline],
            None,
            None,
        ),
    ];

    for &(name, slots, cwd, expect_header) in cases {
        let mut cfg = TuiConfig::default();
        cfg.layout.slots = slots.to_vec();

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        if let Some(dir) = cwd {
            app = app.with_cwd(dir);
        }

        let screen = render_to_string(&app, 90, 14);
        let rows: Vec<&str> = screen.lines().collect();

        if slots.is_empty() {
            assert_eq!(screen.trim(), "", "{name}");
            continue;
        }

        if let Some(expected_header) = expect_header {
            assert_eq!(rows[0].trim(), expected_header, "{name}");
        } else {
            assert!(!screen.contains("ox · gemini-4-hydrogen"), "{name}");
        }
        assert_eq!(
            screen.contains("Type a prompt below"),
            slots.contains(&Transcript),
            "{name}"
        );
        assert_eq!(
            screen.contains("Ask anything..."),
            slots.contains(&Input),
            "{name}"
        );
        assert_eq!(
            screen.contains("◐ 0k"),
            slots.contains(&Statusline),
            "{name}"
        );
        assert_eq!(
            screen.contains("Enter send"),
            slots.contains(&Hints),
            "{name}"
        );
        if slots.first() == Some(&Statusline) {
            assert!(rows[0].contains("gemini-4-hydrogen"), "{name}");
        } else {
            assert!(!rows[0].contains("◐ 0k"), "{name}");
        }
    }

    // Overlay still renders when the Input slot is omitted.
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![Transcript, Statusline];
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.open_overlay(Overlay::confirm("Quit", "Exit now?"));
    let screen = render_to_string(&app, 90, 14);
    assert!(screen.contains("Exit now?"));
}

#[test]
fn nerd_preset_renders_nerd_font_tool_glyphs_and_default_separator() {
    let mut app = App::new("gemini-4-hydrogen")
        .with_tui_config(preset_config("nerd"))
        .with_statusline(StatusLineConfig::default().with_style(StatusLineStyle::Plain));
    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
    });

    let screen = render_to_string(&app, 80, 16);
    assert!(screen.contains("hello"));
    assert!(screen.contains("read"));
    assert!(screen.contains("gemini-4-hydrogen"));
    assert!(
        screen.contains("\u{f196} \u{f00c} read"),
        "expected Nerd Font tool glyphs in screen:\n{screen}"
    );
    assert!(
        screen.contains(" · "),
        "expected inherited default status separator in screen:\n{screen}"
    );
    assert!(
        !screen.contains('\u{e0b1}'),
        "did not expect Powerline chevron separator in plain statusline:\n{screen}"
    );
}

#[test]
fn render_input_border_styles_and_cursor_positioning() {
    let cases = [
        (
            "top_bottom",
            InputBorderStyle::TopBottom,
            "❯ ",
            1,
            '─',
            3,
            11,
        ),
        ("rounded", InputBorderStyle::Rounded, "» ", 2, '╭', 6, 11),
        ("plain", InputBorderStyle::Plain, "> ", 1, '┌', 5, 11),
        ("none", InputBorderStyle::None, "$ ", 2, ' ', 4, 12),
    ];

    for (name, border, prompt, padding_x, border_glyph, base_x, expected_y) in cases {
        let mut cfg = TuiConfig::default();
        cfg.input.border = border;
        cfg.input.prompt = prompt.to_owned();
        cfg.input.padding_x = padding_x;

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.handle_key(key(KeyCode::Char('a')));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        type_text(&mut app, "bc");

        let (screen, cursor) = render_with_cursor(&app, 60, 14);

        assert!(screen.contains(prompt), "{name}");
        assert!(screen.contains("bc"), "{name}");
        if border_glyph != ' ' {
            assert!(screen.contains(border_glyph), "{name}");
        }
        assert_eq!(cursor.x, base_x + 2, "{name}");
        assert_eq!(cursor.y, expected_y, "{name}");
    }
}

#[test]
fn render_uses_configured_prompt_and_hint_separator_for_prompt_style_and_hints() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.message_style = MessageStyle::Prompt;
    cfg.input.prompt = ">> ".into();
    cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input, LayoutSlot::Hints];

    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.submit_user_message("line one\nline two".into(), Vec::new());

    let screen = render_to_string(&app, 90, 12);
    assert!(screen.contains(">> line one"), "screen:\n{screen}");
    assert!(screen.contains("   line two"), "screen:\n{screen}");
    assert!(
        screen.contains("Enter send · Shift+Enter newline · Ctrl+O expand"),
        "screen:\n{screen}"
    );

    let mut ascii_cfg = TuiConfig::default();
    let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii preset");
    ascii_cfg.apply(&ascii_patch);
    ascii_cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input, LayoutSlot::Hints];

    let ascii_app = App::new("gemini-4-hydrogen").with_tui_config(ascii_cfg);
    let ascii_screen = render_to_string(&ascii_app, 90, 12);
    assert!(
        ascii_screen.contains("Enter send | Shift+Enter newline | Ctrl+O expand"),
        "screen:\n{ascii_screen}"
    );
}

#[test]
fn render_subagent_strip_appears_above_input_only_when_active() {
    let mut app = App::new("gemini-4-hydrogen");
    let idle_screen = render_to_string(&app, 80, 12);
    assert!(!idle_screen.contains("reviewer"));
    assert!(!idle_screen.contains("waiting"));

    app.upsert_subagent(SubagentStatus {
        id: "sub-1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("checking diff".into()),
    });
    app.upsert_subagent(SubagentStatus {
        id: "sub-2".into(),
        role: "tester".into(),
        state: SubagentState::Waiting,
    });

    let active_screen = render_to_string(&app, 80, 12);
    let rows: Vec<&str> = active_screen.lines().collect();
    let strip_row = find_row(&active_screen, "checking diff");
    assert!(rows[strip_row].contains("tester (waiting)"));
    assert!(rows[strip_row].contains("⣾ reviewer: checking diff"));
    assert!(rows[strip_row].contains(&app.tui_config().glyphs.status_separator));

    app.tick_spinner();
    let ticked_screen = render_to_string(&app, 80, 12);
    assert!(ticked_screen.contains("⣽ reviewer: checking diff"));

    let input_row = find_row(&active_screen, "Ask anything...");
    assert!(strip_row < input_row);

    // Running subagent with empty detail omits the colon separator.
    app.upsert_subagent(SubagentStatus {
        id: "sub-1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running(String::new()),
    });
    let compact_screen = render_to_string(&app, 80, 12);
    assert!(compact_screen.contains("reviewer"));
    assert!(!compact_screen.contains("reviewer:"));

    // Removing all subagents restores the exact zero-chrome idle layout.
    assert!(app.remove_subagent("sub-1"));
    assert!(app.remove_subagent("sub-2"));
    assert_eq!(render_to_string(&app, 80, 12), idle_screen);
}

#[test]
fn soft_wrapped_single_line_input_grows_height_and_places_cursor() {
    let mut cfg = TuiConfig::default();
    cfg.input.prompt = "> ".to_owned();
    cfg.input.padding_x = 0;
    cfg.input.border = InputBorderStyle::TopBottom;
    cfg.input.min_height = 1;
    cfg.input.max_height = 5;
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

    // Width 12 with "> " (2 cols): "hello world foo" wraps to 2 visual rows:
    // row 0: "> hello" (7 cols), row 1: "world foo" (9 cols).
    type_text(&mut app, "hello world foo");

    let input_h = super::super::input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &app.tui_config().input,
        &app.tui_config().glyphs.attachment,
        12,
    );
    assert_eq!(input_h, 4, "2 wrapped content rows + 2 border rows");

    let (_, cursor) = render_with_cursor(&app, 12, 12);
    assert_eq!(cursor, Position::new(9, 9));

    for _ in 0..7 {
        app.handle_key(key(KeyCode::Left));
    }
    let (_, mid_cursor) = render_with_cursor(&app, 12, 12);
    assert_eq!(mid_cursor, Position::new(2, 9));
}

#[test]
fn ascii_preset_renders_only_seven_bit_ascii_characters() {
    let mut cfg = preset_config("ascii");
    cfg.chrome.show_dividers = true;
    cfg.chrome.tool_style = ToolStyle::Card;
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc::indoc! {"
            # Heading

            - item one
            > quote

            ---

            ```rust
            let x = 1;
            ```

            | A | B |
            | - | - |
            | 1 | 2 |"
        }
        .into(),
    ));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "read".into(),
        arguments: r#"{"path":"a.rs"}"#.into(),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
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
fn render_contextual_hint_anchors_chrome_and_dismisses_with_esc() {
    let mut app = App::new("gemini-4-hydrogen");
    let without_hint = render_to_string(&app, 100, 20);
    let input_y_without = find_row(&without_hint, "Ask anything...");
    let status_y_without = find_row(&without_hint, "gemini-4-hydrogen");

    activate_dynamic_hint(&mut app, "test.tip", "Try /stats for token usage");
    assert!(app.active_hint().is_some());

    // Default layout omits LayoutSlot::Hints, so a transient ContextualHint row is inserted
    // above the input without shifting the input or statusline rows.
    let with_tip = render_to_string(&app, 100, 20);
    let hint_y = find_row(
        &with_tip,
        "Tip: Try /stats for token usage  (Esc to dismiss)",
    );
    let input_y_with = find_row(&with_tip, "Ask anything...");
    let status_y_with = find_row(&with_tip, "gemini-4-hydrogen");

    assert_eq!(input_y_with, input_y_without);
    assert_eq!(status_y_with, status_y_without);
    assert!(hint_y < input_y_with);

    // Pressing Esc when idle with no overlay or trigger dismisses the active hint.
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.active_hint().is_none());

    let after_dismiss = render_to_string(&app, 100, 20);
    assert!(!after_dismiss.contains("Tip: Try /stats for token usage"));
}

#[test]
fn render_hints_slot_shows_active_tip_and_falls_back_to_default_items() {
    let mut config = TuiConfig::default();
    config.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(config);

    let fallback = render_to_string(&app, 100, 20);
    assert!(fallback.contains("Enter send"));
    assert!(fallback.contains("Ctrl+C quit"));

    activate_dynamic_hint(&mut app, "test.slot", "Press Ctrl+O to expand");

    let with_tip = render_to_string(&app, 100, 20);
    assert!(with_tip.contains("Tip: Press Ctrl+O to expand  (Esc to dismiss)"));
    assert!(!with_tip.contains("Enter send"));
}

#[test]
fn render_disabled_hints_omits_contextual_hint_in_default_layout() {
    let mut cfg = TuiConfig::default();
    cfg.hints.enabled = false;
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

    activate_dynamic_hint(&mut app, "test.disabled", "Should not render");
    assert!(app.active_hint().is_none());

    let screen = render_to_string(&app, 90, 20);
    assert!(!screen.contains("Should not render"));
    assert!(!screen.contains("Tip:"));
}

#[test]
fn render_input_displays_pending_attachment_chips_and_expands_height() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");

    let mut app = App::new("gemini-4-hydrogen");
    let base_height = super::super::input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &app.tui_config().input,
        &app.tui_config().glyphs.attachment,
        80,
    );
    app.handle_paste(png.display().to_string());
    let with_chip_height = super::super::input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &app.tui_config().input,
        &app.tui_config().glyphs.attachment,
        80,
    );
    assert_eq!(with_chip_height, base_height + 1);

    let rendered = render_to_string(&app, 80, 16);
    assert!(rendered.contains("◫ [image/png: shot.png]"));
}

#[test]
fn render_records_transcript_viewport_height_for_borderless_and_bordered_configs() {
    let borderless_app = App::new("gemini-4-hydrogen");
    assert_eq!(borderless_app.viewport_height(), 0);
    _ = render_to_string(&borderless_app, 80, 20);
    let borderless_height = borderless_app.viewport_height();
    assert!(borderless_height > 2);

    let mut bordered_cfg = TuiConfig::default();
    bordered_cfg.chrome.transcript_border = true;
    let bordered_app = App::new("gemini-4-hydrogen").with_tui_config(bordered_cfg);
    assert_eq!(bordered_app.viewport_height(), 0);
    _ = render_to_string(&bordered_app, 80, 20);
    assert_eq!(bordered_app.viewport_height(), borderless_height - 2);
}

#[test]
fn render_aligns_main_surfaces_on_col_0_and_statusline_edges() {
    let with_status = |style| {
        StatusLineConfig::with_segments(
            vec![StatusSegment::Model, StatusSegment::Context],
            vec![StatusSegment::Expanded, StatusSegment::Status],
        )
        .with_style(style)
    };

    for (style, expected_first_col, expected_first_ch, expected_last_col, expected_last_ch) in [
        (StatusLineStyle::Pill, 0, '\u{e0b6}', 79, '\u{e0b4}'),
        (StatusLineStyle::Plain, 1, 'g', 78, 'g'),
    ] {
        let mut app = App::new("gemini-4-hydrogen").with_statusline(with_status(style));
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
        assert_eq!(transcript_prompt_col, 0, "{style:?}: transcript ❯ at col 0");

        let activity_row = rows
            .iter()
            .find(|r| r.contains("Thinking..."))
            .expect("activity indicator row");
        let activity_col = activity_row
            .chars()
            .position(|c| c == '⣾')
            .expect("activity spinner glyph");
        assert_eq!(activity_col, 0, "{style:?}: activity spinner at col 0");

        let rule_rows: Vec<&&str> = rows
            .iter()
            .filter(|r| r.chars().all(|c| c == '─') && r.chars().count() == 80)
            .collect();
        assert_eq!(rule_rows.len(), 2, "{style:?}: full-width top/bottom rules");

        let input_row = rows
            .iter()
            .find(|r| r.contains("Working..."))
            .expect("input row");
        let input_prompt_col = input_row
            .chars()
            .position(|c| c == '❯')
            .expect("input prompt glyph");
        assert_eq!(input_prompt_col, 0, "{style:?}: input ❯ at col 0");

        let status_row = rows.last().expect("statusline row");
        let status_first_col = status_row
            .chars()
            .position(|c| c != ' ')
            .expect("non-space statusline cell");
        assert_eq!(
            status_first_col, expected_first_col,
            "{style:?}: statusline start col"
        );
        assert_eq!(
            status_row.chars().nth(expected_first_col),
            Some(expected_first_ch),
            "{style:?}: statusline first char"
        );
        assert_eq!(
            status_row.chars().nth(expected_last_col),
            Some(expected_last_ch),
            "{style:?}: statusline last char"
        );
        if style == StatusLineStyle::Plain {
            assert_eq!(
                status_row.chars().last(),
                Some(' '),
                "plain statusline keeps 1-cell right bar padding"
            );
        }
    }

    let mut pl_app =
        App::new("gemini-4-hydrogen").with_statusline(with_status(StatusLineStyle::Powerline));
    pl_app.submit_user_message("hello world".into(), Vec::new());
    let pl_screen = render_to_string(&pl_app, 80, 12);
    let pl_status_row = pl_screen.lines().last().expect("powerline statusline row");
    assert_eq!(pl_status_row.chars().nth(1), Some('g'));
    assert_eq!(
        pl_status_row.chars().nth(78),
        Some('g'),
        "powerline right pill text ends at col 78 with pill background extending to right edge col 79"
    );
}

#[test]
fn render_activity_indicator_above_input_when_busy_and_hides_when_idle() {
    let mut app = App::new("gemini-4-hydrogen");
    let idle_screen = render_to_string(&app, 80, 14);
    assert!(!idle_screen.contains("Thinking..."));
    assert!(!idle_screen.contains('⣾'));

    app.submit_user_message("check status".into(), Vec::new());
    app.set_turn_started_at(Instant::now().checked_sub(Duration::from_secs(4)));

    let thinking_screen = render_to_string(&app, 80, 14);
    let rows: Vec<&str> = thinking_screen.lines().collect();
    let activity_y = find_row(&thinking_screen, "⣾ Thinking... (4s)");
    let input_top_rule_y = rows
        .iter()
        .position(|r| r.chars().all(|c| c == '─') && r.chars().count() == 80)
        .expect("input top border row");
    assert_eq!(activity_y + 1, input_top_rule_y);
    assert_eq!(rows[activity_y].chars().position(|c| c == '⣾'), Some(0));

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
fn render_activity_indicator_hides_when_disabled_in_chrome_config() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.activity_indicator = false;
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

    app.submit_user_message("check status".into(), Vec::new());
    app.set_turn_started_at(Instant::now().checked_sub(Duration::from_secs(4)));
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
    });
    assert!(!app.needs_spinner());

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    assert!(!app.needs_spinner());

    app.upsert_subagent(SubagentStatus {
        id: "sub-1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("checking diff".into()),
    });
    assert!(app.needs_spinner());
}

#[test]
fn render_activity_indicator_uses_ascii_spinner_frames_in_ascii_preset() {
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(preset_config("ascii"));
    app.submit_user_message("run ascii".into(), Vec::new());
    app.set_turn_started_at(Instant::now().checked_sub(Duration::from_secs(2)));

    for expected_frame in ["|", "/", "-", "\\", "|"] {
        let screen = render_to_string(&app, 80, 14);
        let expected = format!("{expected_frame} Thinking... (2s)");
        assert!(
            screen.contains(&expected),
            "expected `{expected}` in:\n{screen}"
        );
        app.tick_spinner();
    }
}

#[test]
fn render_activity_indicator_uses_nerd_and_custom_spinner_frames() {
    let mut nerd_app = App::new("gemini-4-hydrogen").with_tui_config(preset_config("nerd"));
    nerd_app.submit_user_message("run nerd".into(), Vec::new());
    nerd_app.set_turn_started_at(Instant::now().checked_sub(Duration::from_secs(3)));

    for expected_frame in [
        "\u{ee06}", "\u{ee07}", "\u{ee08}", "\u{ee09}", "\u{ee0a}", "\u{ee0b}", "\u{ee06}",
    ] {
        let screen = render_to_string(&nerd_app, 80, 14);
        let expected = format!("{expected_frame} Thinking... (3s)");
        assert!(
            screen.contains(&expected),
            "expected `{expected}` in:\n{screen}"
        );
        nerd_app.tick_spinner();
    }

    let mut cfg = TuiConfig::default();
    cfg.glyphs.spinner = GlyphFrames::Single("*".into());
    let mut static_app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    static_app.submit_user_message("run static".into(), Vec::new());
    static_app.set_turn_started_at(Instant::now().checked_sub(Duration::from_secs(1)));

    for _ in 0..3 {
        let screen = render_to_string(&static_app, 80, 14);
        assert!(
            screen.contains("* Thinking... (1s)"),
            "expected static spinner in:\n{screen}"
        );
        static_app.tick_spinner();
    }
}

#[test]
fn render_sizes_statusline_slot_for_multiline_external_command_output() {
    let mut app = App::new("gemini-4-hydrogen")
        .with_statusline(StatusLineConfig::with_command(vec!["statusline".into()]));

    // Two-line ANSI external statusline allocates 2 bottom rows and renders both lines.
    app.set_external_statusline(Some(
        concat!(
            "\x1b[32m",
            "ext-row-1\x1b[0m\n",
            "\x1b[34m",
            "ext-row-2\x1b[0m\n\n",
        )
        .into(),
    ));
    let screen_two = render_to_string(&app, 60, 12);
    let rows_two: Vec<&str> = screen_two.lines().collect();
    assert_eq!(rows_two.len(), 12);
    assert!(
        rows_two[10].starts_with("ext-row-1"),
        "row 10: {:?}",
        rows_two[10]
    );
    assert!(
        rows_two[11].starts_with("ext-row-2"),
        "row 11: {:?}",
        rows_two[11]
    );

    // Output exceeding 4 lines caps the statusline slot height at 4 rows.
    app.set_external_statusline(Some("line-1\nline-2\nline-3\nline-4\nline-5\n\n".into()));
    let screen_capped = render_to_string(&app, 60, 14);
    let rows_capped: Vec<&str> = screen_capped.lines().collect();
    assert_eq!(rows_capped.len(), 14);
    assert!(
        rows_capped[10].starts_with("line-1"),
        "row 10: {:?}",
        rows_capped[10]
    );
    assert!(
        rows_capped[11].starts_with("line-2"),
        "row 11: {:?}",
        rows_capped[11]
    );
    assert!(
        rows_capped[12].starts_with("line-3"),
        "row 12: {:?}",
        rows_capped[12]
    );
    assert!(
        rows_capped[13].starts_with("line-4"),
        "row 13: {:?}",
        rows_capped[13]
    );
    assert!(!screen_capped.contains("line-5"));
}
