use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Position;

use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};

use super::render;
use crate::app::{App, SubagentState, SubagentStatus};
use crate::input::overlay::Overlay;
use crate::style::config::{
    Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiConfig,
};

fn render_to_string(app: &App, width: u16, height: u16) -> String {
    let (screen, _) = render_with_cursor(app, width, height);
    screen
}

fn render_with_cursor(app: &App, width: u16, height: u16) -> (String, Position) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    let cursor = terminal.get_cursor_position().expect("cursor position");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    (out, cursor)
}

#[test]
fn render_shows_borderless_transcript_prompt_placeholder_and_status_bar() {
    let app = App::new("gemini-4-hydrogen");
    let (screen, cursor) = render_with_cursor(&app, 90, 12);

    assert!(!screen.contains(" Transcript "));
    assert!(!screen.contains(" Input ("));
    assert!(screen.contains("Type a prompt below"));
    assert!(screen.contains("❯ Ask anything... (/help)"));
    assert!(screen.contains("gemini-4-hydrogen"));
    assert!(screen.contains("◐ 0k"));
    assert!(!screen.contains("idle"));
    // padding_x (0) + prompt width (2) = x=2
    assert_eq!(cursor.x, 2);
}

#[test]
fn render_displays_transcript_entries_collapsible_tools_and_markdown() {
    let mut app = App::new("gemini-4-hydrogen");
    app.submit_user_message("check files\nline two".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta("reading repo".into()));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "Cargo.toml"}),
    });

    let running_screen = render_to_string(&app, 90, 16);
    assert!(running_screen.contains("▸ ⋯ read"));
    assert!(running_screen.contains("Working..."));

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "first line\nsecond line".into(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "bash".into(),
        content: "permission denied".into(),
        is_error: true,
    });
    app.apply_agent_event(AgentEvent::TextDelta("# Done\n- item `ok`".into()));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 120,
        output_tokens: 45,
        ..Usage::default()
    }));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::MaxTurnsReached,
        turns: 2,
        messages: Vec::new(),
    });

    let compact_screen = render_to_string(&app, 90, 24);
    assert!(compact_screen.contains("❯ check files"));
    assert!(compact_screen.contains("   line two"));
    assert!(compact_screen.contains("▎ reading repo"));
    assert!(compact_screen.contains("▸ ✓ read  first line"));
    assert!(!compact_screen.contains("second line"));
    assert!(compact_screen.contains("▸ ✗ bash  permission denied"));
    assert!(compact_screen.contains("Done"));
    assert!(!compact_screen.contains("ox> Done"));
    assert!(compact_screen.contains("• item ok"));
    assert!(compact_screen.contains("· max turns (2) reached"));
    assert!(compact_screen.contains("◐ 0.1k"));

    // Toggle Ctrl+O to expand tool arguments and full output
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let expanded_screen = render_to_string(&app, 90, 28);
    assert!(expanded_screen.contains("expanded"));
    assert!(expanded_screen.contains("▾ ✓ read"));
    assert!(expanded_screen.contains(r#"args: {"path":"Cargo.toml"}"#));
    assert!(expanded_screen.contains("second line"));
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
    // Rounded border (1) + padding_x (0) + prompt width (2) = x=3
    assert_eq!(cursor.x, 3);
}

#[test]
fn render_displays_inline_overlays_between_transcript_and_input() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_overlay(Overlay::select(
        "Model",
        vec!["gemini-4-hydrogen".into(), "gpt-6.2".into()],
    ));
    let select_screen = render_to_string(&app, 90, 16);
    assert!(select_screen.contains("Model (Enter select, Esc cancel)"));
    assert!(select_screen.contains("> gemini-4-hydrogen"));

    app.open_overlay(Overlay::confirm("Clear", "Discard history?"));
    let confirm_screen = render_to_string(&app, 90, 16);
    assert!(confirm_screen.contains("Discard history?"));
    assert!(confirm_screen.contains("[Yes]"));
    assert!(confirm_screen.contains("[No]"));

    app.open_overlay(Overlay::input("Tag"));
    let input_screen = render_to_string(&app, 90, 16);
    assert!(input_screen.contains("Tag (Enter confirm, Esc cancel)"));
}

#[test]
fn render_select_overlay_slides_window_past_visible_limit() {
    let mut app = App::new("gemini-4-hydrogen");
    let items: Vec<String> = (0..10).map(|i| format!("option-{i}")).collect();
    app.open_overlay(Overlay::select("Pick", items));

    for _ in 0..7 {
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }

    let screen = render_to_string(&app, 90, 16);
    assert!(screen.contains("> option-7"));
    assert!(!screen.contains("option-0"));
}

#[test]
fn render_reflects_input_and_scroll_offset() {
    let mut app = App::new("gemini-4-hydrogen");
    for i in 0..10 {
        app.submit_user_message(format!("msg-{i}"), Vec::new());
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }
    app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));

    let bottom_screen = render_to_string(&app, 80, 10);
    assert!(bottom_screen.contains("msg-9"));
    assert!(bottom_screen.contains("hi"));

    app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    let top_screen = render_to_string(&app, 80, 10);
    assert!(top_screen.contains("msg-0"));
}

#[test]
fn render_displays_hidden_turns_divider_after_clear_screen() {
    let mut app = App::new("gemini-4-hydrogen");
    for i in 1..=3 {
        app.submit_user_message(format!("turn-{i}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(format!("reply-{i}")));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }

    // Default keeps 2 turns, hiding 1 earlier turn.
    app.clear_screen(None);
    let one_hidden = render_to_string(&app, 80, 16);
    assert!(one_hidden.contains("── 1 earlier turn hidden ──"));
    assert!(!one_hidden.contains("turn-1"));
    assert!(one_hidden.contains("turn-2"));
    assert!(one_hidden.contains("turn-3"));

    // Keeping 1 turn hides 2 earlier turns (plural label).
    app.clear_screen(Some(1));
    let two_hidden = render_to_string(&app, 80, 16);
    assert!(two_hidden.contains("── 2 earlier turns hidden ──"));
    assert!(!two_hidden.contains("turn-2"));
    assert!(two_hidden.contains("turn-3"));

    // Keeping 0 turns still renders the divider instead of the empty placeholder.
    app.clear_screen(Some(0));
    let all_hidden = render_to_string(&app, 80, 16);
    assert!(all_hidden.contains("── 3 earlier turns hidden ──"));
    assert!(!all_hidden.contains("Type a prompt below"));
}

#[test]
fn render_reuses_markdown_cache_and_scrolls_wrapped_lines() {
    let mut app = App::new("gemini-4-hydrogen");
    app.submit_user_message("hi".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        "First closed line\nSecond line with enough words to wrap onto multiple visual rows in a narrow viewport TAIL_MARKER".into(),
    ));

    let narrow = render_to_string(&app, 28, 10);
    assert!(
        narrow.contains("TAIL_MARKER"),
        "wrapped bottom line should stay visible when pinned to bottom: {narrow}"
    );
    assert!(
        app.markdown_caches()
            .borrow()
            .iter()
            .any(|cache| cache.cached_len() > 0),
        "assistant entry should populate incremental markdown cache"
    );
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
        ("rounded", InputBorderStyle::Rounded, "» ", 2, '╭', 5, 11),
        ("plain", InputBorderStyle::Plain, "> ", 1, '┌', 4, 11),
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
fn render_message_styles_cover_all_variants() {
    let cases = [
        (
            "accent_bar",
            MessageStyle::AccentBar,
            "▎ hello",
            "▎ plan",
            "reply",
            "· max turns (1) reached",
        ),
        (
            "prompt",
            MessageStyle::Prompt,
            "❯ hello",
            "▎ plan",
            "reply",
            "· max turns (1) reached",
        ),
        (
            "prefix",
            MessageStyle::Prefix,
            "you> hello",
            "thinking> plan",
            "ox> reply",
            "[system] max turns (1) reached",
        ),
        (
            "box",
            MessageStyle::Box,
            "╭───",
            "▎ plan",
            "reply",
            "· max turns (1) reached",
        ),
    ];

    for (name, style, expected_user, expected_thinking, expected_asst, expected_sys) in cases {
        let mut cfg = TuiConfig::default();
        cfg.chrome.message_style = style;

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.submit_user_message("hello\nline two".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta("plan".into()));
        app.apply_agent_event(AgentEvent::TextDelta("reply".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 1,
            messages: Vec::new(),
        });

        let screen = render_to_string(&app, 80, 22);

        assert!(screen.contains(expected_user), "{name}");
        assert!(screen.contains("line two"), "{name}");
        assert!(screen.contains(expected_thinking), "{name}");
        assert!(screen.contains(expected_asst), "{name}");
        assert!(screen.contains(expected_sys), "{name}");
    }
}

#[test]
fn render_tool_styles_cover_compact_and_card_states() {
    let cases = [
        (
            "compact collapsed",
            ToolStyle::Compact,
            false,
            "▸ ⋯ scan",
            "▸ ✓ read  out1",
            "▸ ✗ bash  err1",
        ),
        (
            "compact expanded",
            ToolStyle::Compact,
            true,
            "▾ ⋯ scan",
            "  │ out: out1",
            "  │ err: err1",
        ),
        (
            "card collapsed",
            ToolStyle::Card,
            false,
            "╭─ ▸ ⋯ scan",
            "╭─ ▸ ✓ read",
            "╭─ ▸ ✗ bash",
        ),
        (
            "card expanded",
            ToolStyle::Card,
            true,
            r#"│ args: {"k":1}"#,
            "│ out: out1",
            "│ err: err1",
        ),
    ];

    for (name, tool_style, expanded, expect_running, expect_ok, expect_err) in cases {
        let mut cfg = TuiConfig::default();
        cfg.chrome.tool_style = tool_style;

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "scan".into(),
            arguments: serde_json::json!({"k": 1}),
        });
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c2".into(),
            name: "read".into(),
            arguments: serde_json::json!({"p": "a"}),
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c2".into(),
            name: "read".into(),
            content: "out1\nout2".into(),
            is_error: false,
        });
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c3".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"cmd": "ls"}),
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c3".into(),
            name: "bash".into(),
            content: "err1\nerr2".into(),
            is_error: true,
        });

        if expanded {
            app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        }

        let screen = render_to_string(&app, 80, 32);

        assert!(screen.contains(expect_running), "{name}: {screen}");
        assert!(screen.contains(expect_ok), "{name}: {screen}");
        assert!(screen.contains(expect_err), "{name}: {screen}");
        if expanded {
            assert!(screen.contains("out2"), "{name}");
            assert!(screen.contains("err2"), "{name}");
        }
    }
}

#[test]
fn render_density_and_dividers_control_entry_spacing() {
    let cases = [
        (
            "compact without dividers",
            Density::Compact,
            false,
            1,
            false,
        ),
        ("normal without dividers", Density::Normal, false, 2, false),
        (
            "relaxed without dividers",
            Density::Relaxed,
            false,
            3,
            false,
        ),
        ("normal with dividers", Density::Normal, true, 3, true),
    ];

    for (name, density, show_dividers, expected_row_delta, expect_divider) in cases {
        let mut cfg = TuiConfig::default();
        cfg.chrome.density = density;
        cfg.chrome.show_dividers = show_dividers;

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.submit_user_message("first".into(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta("second".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });

        let screen = render_to_string(&app, 60, 14);
        let rows: Vec<&str> = screen.lines().collect();
        let first_row = rows
            .iter()
            .position(|r| r.contains("first"))
            .expect("first row");
        let second_row = rows
            .iter()
            .position(|r| r.contains("second"))
            .expect("second row");

        assert_eq!(second_row - first_row, expected_row_delta, "{name}");
        assert_eq!(
            rows[first_row + 1].contains("────────"),
            expect_divider,
            "{name}"
        );
    }
}

#[test]
fn render_trims_trailing_blank_lines_in_thinking_blocks() {
    let mut app = App::new("gemini-4-hydrogen");
    app.submit_user_message("hi".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta("step one\n\n  \n".into()));
    app.apply_agent_event(AgentEvent::TextDelta("done".into()));

    let screen = render_to_string(&app, 60, 14);
    let accent_rows: Vec<&str> = screen
        .lines()
        .filter(|row| row.trim_start().starts_with('▎'))
        .collect();
    // Only the thinking block ("step one") uses the accent bar, without trailing empty rows.
    assert!(screen.contains("❯ hi"), "missing user prompt:\n{screen}");
    assert_eq!(accent_rows.len(), 1, "unexpected accent rows:\n{screen}");
    assert!(accent_rows[0].contains("step one"));
}

#[test]
fn render_preserves_accent_bar_on_wrapped_user_and_thinking_lines() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.message_style = MessageStyle::AccentBar;
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.submit_user_message(
        "alpha beta gamma delta epsilon zeta eta theta".into(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "first second third fourth fifth sixth seventh".into(),
    ));

    // Narrow width (24 cols, padding_x=1 -> inner_width=22, content_width=20) forces wrapping.
    let screen = render_to_string(&app, 24, 16);
    let rows: Vec<&str> = screen.lines().collect();

    let alpha_idx = rows
        .iter()
        .position(|r| r.contains("alpha"))
        .expect("alpha row");
    let theta_idx = rows
        .iter()
        .position(|r| r.contains("theta"))
        .expect("theta row");
    assert!(theta_idx > alpha_idx, "user message should wrap:\n{screen}");
    for row in &rows[alpha_idx..=theta_idx] {
        assert!(
            row.trim_start().starts_with("▎ "),
            "wrapped user row lost accent bar: {row:?}\n{screen}"
        );
    }

    let first_idx = rows
        .iter()
        .position(|r| r.contains("first"))
        .expect("first row");
    let seventh_idx = rows
        .iter()
        .position(|r| r.contains("seventh"))
        .expect("seventh row");
    assert!(
        seventh_idx > first_idx,
        "thinking block should wrap:\n{screen}"
    );
    for row in &rows[first_idx..=seventh_idx] {
        assert!(
            row.trim_start().starts_with("▎ "),
            "wrapped thinking row lost accent bar: {row:?}\n{screen}"
        );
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
    assert!(rows[strip_row].contains(&app.tui_config().glyphs.tool_running));
    assert!(rows[strip_row].contains(&app.tui_config().glyphs.status_separator));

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

    let input_h = super::input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &app.tui_config().input,
        &app.tui_config().glyphs.attachment,
        12,
    );
    assert_eq!(input_h, 4, "2 wrapped content rows + 2 border rows");

    let (_, cursor) = render_with_cursor(&app, 12, 12);
    // Layout height 12: transcript (7) + input (4, rows 7..11, content rows 8..10) + status (1).
    assert_eq!(cursor, Position::new(9, 9));

    // Move cursor inside "world" ("hello wo|rld foo"): "world" wraps onto row 1 because of the
    // characters after the cursor, so the cursor must stay on row 1 at col 2.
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
            | 1 | 2 |
        "}
        .trim_end()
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
fn render_palette_overlay_and_markdown_help_entry() {
    let mut app = App::new("gemini-4-hydrogen");
    for ch in "/help".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let help_rendered = render_to_string(&app, 90, 70);
    assert!(help_rendered.contains("Slash Commands"));
    assert!(help_rendered.contains("Keybindings"));

    app.open_palette();
    let palette_rendered = render_to_string(&app, 90, 24);
    assert!(palette_rendered.contains("Command Palette"));
    assert!(palette_rendered.contains("⌕ Type to filter..."));
    assert!(palette_rendered.contains("────"));

    for ch in "zzzz-no-match".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let empty_rendered = render_to_string(&app, 90, 24);
    assert!(empty_rendered.contains("⌕ zzzz-no-match"));
    assert!(empty_rendered.contains("(no matching commands)"));
}

#[test]
fn render_palette_overlay_aligns_description_column() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_palette();
    let rendered = render_to_string(&app, 100, 24);
    let entry_lines: Vec<&str> = rendered
        .lines()
        .filter(|line| line.contains("│  ") || line.contains("│ > "))
        .collect();
    assert!(
        entry_lines.len() >= 2,
        "expected multiple palette rows, got:\n{rendered}"
    );

    let desc_cols: Vec<usize> = entry_lines
        .iter()
        .map(|line| {
            // Skip border ("│ "), selection prefix ("> " or "  "), then find the "  " before description.
            let after_prefix = line
                .split_once("│ > ")
                .or_else(|| line.split_once("│   "))
                .expect("palette row prefix")
                .1;
            let trimmed_start = after_prefix.find("  ").expect("gap before description");
            let rest = &after_prefix[trimmed_start..];
            let desc_offset = rest
                .find(|ch: char| ch != ' ')
                .expect("non-space description start");
            trimmed_start + desc_offset
        })
        .collect();
    assert!(
        desc_cols.windows(2).all(|pair| pair[0] == pair[1]),
        "palette descriptions should start at the same column, got {desc_cols:?} in:\n{rendered}"
    );
}

#[test]
fn render_completion_popup_aligns_description_column() {
    let mut app = App::new("gemini-4-hydrogen");
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    let rendered = render_to_string(&app, 100, 24);
    let popup_lines: Vec<&str> = rendered
        .lines()
        .filter(|line| line.contains("[cmd]"))
        .collect();
    assert!(
        popup_lines.len() >= 2,
        "expected multiple completion rows, got:\n{rendered}"
    );

    let desc_cols: Vec<usize> = popup_lines
        .iter()
        .map(|line| {
            let after_tag = line.split_once("[cmd] ").expect("cmd tag").1;
            let gap = after_tag.find("  ").expect("gap before description");
            let rest = &after_tag[gap..];
            let desc_offset = rest
                .find(|ch: char| ch != ' ')
                .expect("non-space description start");
            gap + desc_offset
        })
        .collect();
    assert!(
        desc_cols.windows(2).all(|pair| pair[0] == pair[1]),
        "completion descriptions should start at the same column, got {desc_cols:?} in:\n{rendered}"
    );
}

#[test]
fn render_completion_popup_highlights_selected_row_source_tag() {
    let mut app = App::new("gemini-4-hydrogen");
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));

    let width = 100;
    let height = 24;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(&app, frame))
        .expect("draw frame");
    let buf = terminal.backend().buffer();

    let selected_style = app.theme().overlay.selected;
    let muted_style = app.theme().chrome.muted;

    let row_text =
        |y: u16| -> String { (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>() };

    let selected_y = (0..height)
        .find(|&y| row_text(y).contains("> [cmd]"))
        .expect("selected completion row");
    let selected_line = row_text(selected_y);
    let tag = "[cmd]";
    let tag_x = u16::try_from(selected_line.find(tag).expect("source tag on selected row"))
        .expect("column fits in u16");
    let tag_len = u16::try_from(tag.len()).expect("tag length fits in u16");
    for offset in 0..tag_len {
        let cell_style = buf[(tag_x + offset, selected_y)].style();
        assert_eq!(
            cell_style.fg, selected_style.fg,
            "selected row source_tag fg at offset {offset} should match overlay.selected"
        );
        assert_eq!(
            cell_style.bg, selected_style.bg,
            "selected row source_tag bg at offset {offset} should match overlay.selected"
        );
        assert_eq!(
            cell_style.add_modifier, selected_style.add_modifier,
            "selected row source_tag modifiers at offset {offset} should match overlay.selected"
        );
    }

    let unselected_y = (0..height)
        .find(|&y| {
            let line = row_text(y);
            line.contains("  [cmd]") && !line.contains("> [cmd]")
        })
        .expect("unselected completion row");
    let unselected_line = row_text(unselected_y);
    let unselected_tag_x = u16::try_from(
        unselected_line
            .find(tag)
            .expect("source tag on unselected row"),
    )
    .expect("column fits in u16");
    let unselected_cell_style = buf[(unselected_tag_x, unselected_y)].style();
    assert_eq!(
        unselected_cell_style.fg, muted_style.fg,
        "unselected row source_tag fg should match chrome.muted"
    );
    assert_ne!(
        unselected_cell_style.bg, selected_style.bg,
        "unselected row source_tag should not use overlay.selected bg"
    );
}

#[test]
fn render_completion_popup_and_shell_transcript_entry() {
    let mut app = App::new("gemini-4-hydrogen");
    app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
    app.record_shell_result("false".into(), "boom".into(), Some(1), false);

    for ch in "/he".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }

    let rendered = render_to_string(&app, 90, 24);
    assert!(rendered.contains("[shell] !echo hi (exit 0)"));
    assert!(rendered.contains("[shell:local] !false (exit 1)"));
    assert!(rendered.contains("[cmd] /help"));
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
    let base_height = super::input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &app.tui_config().input,
        &app.tui_config().glyphs.attachment,
        80,
    );
    app.handle_paste(png.display().to_string());
    let with_chip_height = super::input::compute_input_height(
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
fn render_fullscreen_rewind_shows_transcript_and_footer() {
    let mut app = App::new("gemini-4-hydrogen").with_messages(vec![
        ox_core::message::Message::user("first prompt"),
        ox_core::message::Message::assistant("first answer"),
        ox_core::message::Message::user("second prompt"),
        ox_core::message::Message::assistant("second answer"),
    ]);

    for ch in "/rewind".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let rendered = render_to_string(&app, 100, 16);
    assert!(rendered.contains("first prompt"));
    assert!(rendered.contains("second prompt"));
    assert!(rendered.contains("Rewind [turn 2/2]"));
    assert!(rendered.contains("Enter rewind"));
    assert!(rendered.contains("f fork"));
    assert!(!rendered.contains("gemini-4-hydrogen"));

    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    let rendered_prev = render_to_string(&app, 100, 16);
    assert!(rendered_prev.contains("Rewind [turn 1/2]"));
}

#[test]
fn render_fullscreen_resume_wide_split_and_narrow_layouts() {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("session-1", "Refactor TUI", "claude-sonnet", "/work/ox")
            .unwrap();
        guard
            .append_message(
                "session-1",
                &ox_core::message::Message::user("preview hello"),
            )
            .unwrap();
        guard
            .append_message(
                "session-1",
                &ox_core::message::Message::assistant("preview reply"),
            )
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/work/ox")
        .with_session_id("session-1")
        .with_session_store(store);

    for ch in "/resume".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    // Wide terminal (>= 100 cols): shows both list and preview side by side.
    let wide = render_to_string(&app, 110, 16);
    assert!(wide.contains("[Current Folder]"));
    assert!(wide.contains("Refactor TUI"));
    assert!(wide.contains("[current]"));
    assert!(wide.contains("preview hello"));
    assert!(wide.contains("Enter resume"));

    // Narrow terminal (< 100 cols): list-only until Ctrl+E toggles preview.
    let narrow_list = render_to_string(&app, 80, 16);
    assert!(narrow_list.contains("Refactor TUI"));
    assert!(narrow_list.contains("Ctrl+E preview"));
    assert!(!narrow_list.contains("preview hello"));

    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    let narrow_preview = render_to_string(&app, 80, 16);
    assert!(narrow_preview.contains("preview hello"));
}

#[test]
fn render_fullscreen_resume_footers_empty_list_and_preview_states() {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let fork_id = {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-active", "", "claude-sonnet", "/a/b/c/ox")
            .unwrap();
        guard
            .append_message("s-active", &ox_core::message::Message::user("only one"))
            .unwrap();
        let forked = guard.fork_session("s-active", None).unwrap();
        guard
            .create_session("s-empty", "Empty Session", "claude-sonnet", "/a/b/c/ox")
            .unwrap();
        forked
    };

    let mut ascii_cfg = TuiConfig::default();
    let ascii_patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii preset");
    ascii_cfg.apply(&ascii_patch);

    let mut app = App::new("claude-sonnet")
        .with_tui_config(ascii_cfg)
        .with_cwd("/a/b/c/ox")
        .with_session_id("s-active")
        .with_session_store(store);

    for ch in "/resume".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    // Wide layout with ASCII border, untitled session, fork badge, and shortened path.
    let wide = render_to_string(&app, 110, 16);
    assert!(wide.contains("(untitled)"));
    assert!(wide.contains("[fork]"));
    assert!(wide.contains("1 msg"));
    assert!(wide.contains("…/c/ox"));

    // Filter to s-empty so it is deterministically selected for empty-preview, rename, and delete.
    for ch in "s-empty".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let wide_empty = render_to_string(&app, 110, 16);
    assert!(wide_empty.contains("No messages in this session yet."));

    // Narrow preview-only mode on the empty session.
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    let narrow_empty_preview = render_to_string(&app, 80, 16);
    assert!(narrow_empty_preview.contains("Empty Session"));
    assert!(narrow_empty_preview.contains("No messages in this session yet."));
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));

    // Rename footer.
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    let rename_screen = render_to_string(&app, 100, 16);
    assert!(rename_screen.contains("Rename: Empty Session_"));
    assert!(rename_screen.contains("(Enter save · Esc cancel)"));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Delete-confirm footer (on non-active session).
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let delete_screen = render_to_string(&app, 100, 16);
    assert!(delete_screen.contains("Delete session s-empty? [y/N]"));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Clear query, then filter to s-active for the notice footer.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    for ch in "s-active".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let notice_screen = render_to_string(&app, 100, 16);
    assert!(notice_screen.contains("Cannot delete the active session."));

    // Empty filtered list in both narrow and wide layouts.
    for ch in "zzz-no-match".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let empty_wide = render_to_string(&app, 110, 16);
    assert!(empty_wide.contains("No matching sessions."));
    assert!(empty_wide.contains("Press Tab to search all projects."));
    assert!(empty_wide.contains("No session selected."));
    assert_ne!(fork_id, "");
}
