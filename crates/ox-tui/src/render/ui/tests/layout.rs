use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ratatui::layout::Position;

use super::{render_to_string, render_with_cursor};
use crate::app::{App, SubagentState, SubagentStatus};
use crate::input::overlay::Overlay;
use crate::style::config::{
    Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiConfig,
};

#[test]
fn render_shows_borderless_transcript_prompt_placeholder_and_status_bar() {
    let app = App::new("gemini-4-hydrogen");
    let (screen, cursor) = render_with_cursor(&app, 90, 12);

    assert!(screen.contains("Type a prompt below"));
    assert!(screen.contains("❯ Ask anything... (/help)"));
    assert!(screen.contains("gemini-4-hydrogen"));
    assert!(screen.contains("◐ 0k"));
    assert!(!screen.contains("idle"));
    assert_eq!(cursor.x, 2);
}

#[test]
fn render_respects_configurable_slots_chrome_and_input_borders() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    cfg.input.border = InputBorderStyle::Rounded;
    cfg.input.prompt = "» ".to_owned();
    cfg.chrome.transcript_border = true;
    cfg.chrome.message_style = MessageStyle::Prefix;
    cfg.chrome.tool_style = ToolStyle::Card;
    cfg.chrome.density = Density::Compact;
    cfg.chrome.show_dividers = true;
    cfg.hints.enabled = false;

    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::TextDelta("world".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    let (screen, cursor) = render_with_cursor(&app, 90, 20);
    assert!(screen.contains("ox · gemini-4-hydrogen"));
    assert!(screen.contains("you> hello"));
    assert!(screen.contains("╭─ ▸ ✓ read"));
    assert!(screen.contains("ox> world"));
    assert!(screen.contains("Enter send"));
    assert_eq!(cursor.x, 4);
}

#[test]
fn render_layout_slot_combinations() {
    let cases = [
        (
            "default slots render transcript, input, and bottom statusline",
            vec![
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
            ],
            None,
            false,
            false,
            false,
        ),
        (
            "header with cwd and hints render alongside default slots",
            vec![
                LayoutSlot::Header,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
                LayoutSlot::Hints,
            ],
            Some("/home/u/src/app"),
            true,
            true,
            false,
        ),
        (
            "top statusline renders on first row",
            vec![
                LayoutSlot::Statusline,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
            ],
            None,
            false,
            false,
            true,
        ),
    ];

    for (name, slots, cwd, expect_header, expect_hints, expect_top_status) in cases {
        let mut cfg = TuiConfig::default();
        cfg.layout.slots = slots;

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        if let Some(dir) = cwd {
            app = app.with_cwd(dir);
        }

        let screen = render_to_string(&app, 90, 14);
        let rows: Vec<&str> = screen.lines().collect();

        assert_eq!(
            screen.contains("ox · gemini-4-hydrogen · /home/u/src/app"),
            expect_header,
            "{name}"
        );
        assert_eq!(screen.contains("Enter send"), expect_hints, "{name}");
        if expect_top_status {
            assert!(rows[0].contains("gemini-4-hydrogen"), "{name}");
        } else {
            assert!(!rows[0].contains("◐ 0k"), "{name}");
        }
    }

    // Overlay still renders when the Input slot is omitted.
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Statusline];
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.open_overlay(Overlay::confirm("Quit", "Exit now?"));
    let screen = render_to_string(&app, 90, 14);
    assert!(screen.contains("Exit now?"));
}

#[test]
fn render_handles_empty_or_partial_layout_slots_and_nerd_preset() {
    // Empty layout.slots renders cleanly without panicking.
    let mut empty_cfg = TuiConfig::default();
    empty_cfg.layout.slots = Vec::new();
    let empty_app = App::new("gemini-4-hydrogen").with_tui_config(empty_cfg);
    let empty_screen = render_to_string(&empty_app, 80, 12);
    assert_eq!(empty_screen.trim(), "");

    // Omitting Statusline renders transcript and input without statusline text.
    let mut no_status_cfg = TuiConfig::default();
    no_status_cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input];
    let no_status_app = App::new("gemini-4-hydrogen").with_tui_config(no_status_cfg);
    let no_status_screen = render_to_string(&no_status_app, 80, 12);
    assert!(no_status_screen.contains("Type a prompt below"));
    assert!(no_status_screen.contains("Ask anything..."));
    assert!(!no_status_screen.contains("◐ 0k"));

    // Omitting Transcript renders input and statusline without transcript placeholder.
    let mut no_transcript_cfg = TuiConfig::default();
    no_transcript_cfg.layout.slots = vec![LayoutSlot::Input, LayoutSlot::Statusline];
    let no_transcript_app = App::new("gemini-4-hydrogen").with_tui_config(no_transcript_cfg);
    let no_transcript_screen = render_to_string(&no_transcript_app, 80, 12);
    assert!(!no_transcript_screen.contains("Type a prompt below"));
    assert!(no_transcript_screen.contains("Ask anything..."));
    assert!(no_transcript_screen.contains("gemini-4-hydrogen"));

    // Built-in `nerd` preset renders Nerd Font tool and status separator glyphs.
    let mut nerd_cfg = TuiConfig::default();
    let nerd_patch = crate::style::config::load_builtin_tui_preset("nerd").expect("nerd preset");
    nerd_cfg.apply(&nerd_patch);
    let mut nerd_app = App::new("gemini-4-hydrogen")
        .with_tui_config(nerd_cfg)
        .with_statusline(
            crate::render::statusline::StatusLineConfig::default()
                .with_style(crate::render::statusline::StatusLineStyle::Plain),
        );
    nerd_app.submit_user_message("hello".into(), Vec::new());
    nerd_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
    });
    let nerd_screen = render_to_string(&nerd_app, 80, 16);
    assert!(nerd_screen.contains("hello"));
    assert!(nerd_screen.contains("read"));
    assert!(nerd_screen.contains("gemini-4-hydrogen"));
    assert!(
        nerd_screen.contains("\u{f054} \u{f00c} read"),
        "expected Nerd Font tool glyphs in screen:\n{nerd_screen}"
    );
    assert!(
        nerd_screen.contains('\u{e0b1}'),
        "expected Nerd Font status separator in screen:\n{nerd_screen}"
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
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));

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
fn render_uses_configured_prompt_and_status_separator_for_prompt_style_and_hints() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.message_style = MessageStyle::Prompt;
    cfg.input.prompt = ">> ".into();
    cfg.glyphs.status_separator = " | ".into();
    cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input, LayoutSlot::Hints];

    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.submit_user_message("line one\nline two".into(), Vec::new());

    let screen = render_to_string(&app, 90, 12);
    assert!(screen.contains(">> line one"), "screen:\n{screen}");
    assert!(screen.contains("   line two"), "screen:\n{screen}");
    assert!(
        screen.contains("Enter send | Shift+Enter newline | Ctrl+O expand"),
        "screen:\n{screen}"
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
    let strip_row = rows
        .iter()
        .position(|r| r.contains("reviewer") && r.contains("checking diff"))
        .expect("subagent strip row");
    assert!(rows[strip_row].contains("tester (waiting)"));
    assert!(rows[strip_row].contains("⣾ reviewer: checking diff"));
    assert!(rows[strip_row].contains(&app.tui_config().glyphs.status_separator));

    app.tick_spinner();
    let ticked_screen = render_to_string(&app, 80, 12);
    assert!(ticked_screen.contains("⣽ reviewer: checking diff"));

    let input_row = rows
        .iter()
        .position(|r| r.contains("Ask anything..."))
        .expect("input row");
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
    for ch in "hello world foo".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }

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
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    }
    let (_, mid_cursor) = render_with_cursor(&app, 12, 12);
    assert_eq!(mid_cursor, Position::new(2, 9));
}

#[test]
fn ascii_preset_renders_only_seven_bit_ascii_characters() {
    let mut cfg = TuiConfig::default();
    let patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii preset");
    cfg.apply(&patch);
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
fn render_contextual_hint_in_transient_slot_and_dismiss_with_esc() {
    let mut app = App::new("gemini-4-hydrogen");
    app.hint_engine_mut()
        .push_dynamic("test.tip", "Try /stats for token usage", 100);
    app.evaluate_hints();
    assert!(app.active_hint().is_some());

    // Default layout omits LayoutSlot::Hints, so a transient ContextualHint row is inserted.
    let with_tip = render_to_string(&app, 90, 20);
    assert!(with_tip.contains("Tip: Try /stats for token usage  (Esc to dismiss)"));

    // Pressing Esc when idle with no overlay or trigger dismisses the active hint.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        None
    );
    assert!(app.active_hint().is_none());

    let after_dismiss = render_to_string(&app, 90, 20);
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

    app.hint_engine_mut()
        .push_dynamic("test.slot", "Press Ctrl+O to expand", 100);
    app.evaluate_hints();

    let with_tip = render_to_string(&app, 100, 20);
    assert!(with_tip.contains("Tip: Press Ctrl+O to expand  (Esc to dismiss)"));
    assert!(!with_tip.contains("Enter send"));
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
fn render_contextual_hint_keeps_input_and_statusline_anchored() {
    let mut app = App::new("gemini-4-hydrogen");
    let without_hint = render_to_string(&app, 100, 20);
    let input_y_without = without_hint
        .lines()
        .position(|line| line.contains("Ask anything..."))
        .expect("input row without hint");
    let status_y_without = without_hint
        .lines()
        .position(|line| line.contains("gemini-4-hydrogen"))
        .expect("statusline row without hint");

    app.hint_engine_mut()
        .push_dynamic("test.anchor", "Press Ctrl+O to expand", 100);
    app.evaluate_hints();

    let with_hint = render_to_string(&app, 100, 20);
    let hint_y = with_hint
        .lines()
        .position(|line| line.contains("Tip: Press Ctrl+O to expand"))
        .expect("contextual hint row");
    let input_y_with = with_hint
        .lines()
        .position(|line| line.contains("Ask anything..."))
        .expect("input row with hint");
    let status_y_with = with_hint
        .lines()
        .position(|line| line.contains("gemini-4-hydrogen"))
        .expect("statusline row with hint");

    assert_eq!(input_y_with, input_y_without);
    assert_eq!(status_y_with, status_y_without);
    assert!(hint_y < input_y_with);
}

#[test]
fn render_disabled_hints_omits_contextual_hint_in_default_layout() {
    let mut cfg = TuiConfig::default();
    cfg.hints.enabled = false;
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

    app.hint_engine_mut()
        .push_dynamic("test.disabled", "Should not render", 100);
    app.evaluate_hints();
    assert!(app.active_hint().is_none());

    let screen = render_to_string(&app, 90, 20);
    assert!(!screen.contains("Should not render"));
    assert!(!screen.contains("Tip:"));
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
    use crate::render::statusline::{StatusLineConfig, StatusLineStyle, StatusSegment};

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
    let activity_y = rows
        .iter()
        .position(|r| r.contains("⣾ Thinking... (4s)"))
        .expect("activity row while thinking");
    assert!(!thinking_screen.contains("Esc to interrupt"));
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

    for width in [0_u16, 1, 2, 10] {
        _ = render_to_string(&app, width, 14);
    }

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
fn render_activity_indicator_uses_ascii_spinner_frames_in_ascii_preset() {
    let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii");
    let ascii_tui = crate::style::config::resolve_tui_config(None, None, &ascii_patch);
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(ascii_tui);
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
fn render_sizes_statusline_slot_for_multiline_external_command_output() {
    use crate::render::statusline::StatusLineConfig;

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
