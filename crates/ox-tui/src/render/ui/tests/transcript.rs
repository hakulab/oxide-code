use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};

use super::{key, render_to_string, type_text};
use crate::app::{App, SubagentState, SubagentStatus};
use crate::style::config::{
    Density, GlyphFrames, MessageStyle, ToolStyle, TuiConfig, TuiConfigPatch,
    load_builtin_tui_preset, resolve_tui_config,
};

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
    assert!(running_screen.contains("▸ ⣾ read"));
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
    assert!(compact_screen.contains("  line two"));
    assert!(compact_screen.contains("▎ reading repo"));
    assert!(compact_screen.contains("▸ ✓ read  first line"));
    assert!(!compact_screen.contains("second line"));
    assert!(compact_screen.contains("▸ ✗ bash  permission denied"));
    assert!(compact_screen.contains("Done"));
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
    type_text(&mut app, "hi");

    let bottom_screen = render_to_string(&app, 80, 10);
    assert!(bottom_screen.contains("msg-9"));
    assert!(bottom_screen.contains("hi"));

    for _ in 0..4 {
        app.handle_key(key(KeyCode::PageUp));
    }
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
            "▸ ⣾ scan",
            "▸ ✓ read  out1",
            "▸ ✗ bash  err1",
        ),
        (
            "compact expanded",
            ToolStyle::Compact,
            true,
            "▾ ⣾ scan",
            "  │ out: out1",
            "  │ err: err1",
        ),
        (
            "card collapsed",
            ToolStyle::Card,
            false,
            "╭─ ▸ ⣾ scan",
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
fn render_collapses_multiline_thinking_until_expanded_with_ctrl_o() {
    struct ThinkingCase {
        name: &'static str,
        message_style: MessageStyle,
        thinking: &'static str,
        expected_collapsed: &'static str,
        hidden_when_collapsed: &'static [&'static str],
        expected_expanded: &'static [&'static str],
        collapsed_suffix: &'static str,
    }

    let cases = [
        ThinkingCase {
            name: "default style plural lines",
            message_style: MessageStyle::Prompt,
            thinking: "step one\nstep two\nstep three",
            expected_collapsed: "▎ ▸ step one (+2 lines)",
            hidden_when_collapsed: &["step two", "step three"],
            expected_expanded: &["▎ step one", "▎ step two", "▎ step three"],
            collapsed_suffix: "(+2 lines)",
        },
        ThinkingCase {
            name: "prefix style singular line",
            message_style: MessageStyle::Prefix,
            thinking: "first line\nsecond line",
            expected_collapsed: "thinking> ▸ first line (+1 line)",
            hidden_when_collapsed: &["second line"],
            expected_expanded: &["thinking> first line", "second line"],
            collapsed_suffix: "(+1 line)",
        },
    ];

    for case in cases {
        let mut cfg = TuiConfig::default();
        cfg.chrome.message_style = case.message_style;
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.submit_user_message("inspect workspace".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta(case.thinking.to_owned()));
        app.apply_agent_event(AgentEvent::TextDelta("done".into()));

        let collapsed = render_to_string(&app, 80, 16);
        assert!(
            collapsed.contains(case.expected_collapsed),
            "{}: expected collapsed thinking preview:\n{collapsed}",
            case.name
        );
        for hidden in case.hidden_when_collapsed {
            assert!(
                !collapsed.contains(hidden),
                "{}: collapsed thinking should hide {hidden:?}:\n{collapsed}",
                case.name
            );
        }

        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        let expanded = render_to_string(&app, 80, 18);
        assert!(
            !expanded.contains(case.collapsed_suffix),
            "{}: expanded thinking should not show collapsed summary:\n{expanded}",
            case.name
        );
        for line in case.expected_expanded {
            assert!(
                expanded.contains(line),
                "{}: expected {line:?} in:\n{expanded}",
                case.name
            );
        }
    }
}

#[test]
fn render_collapsed_thinking_truncates_utf8_preview_and_skips_leading_blank_line() {
    let exact_60 = "é".repeat(60);
    let over_60 = "é".repeat(61);
    let cases = [
        (
            "exact 60 multi-byte chars",
            format!("{exact_60}\nsecond"),
            format!("▎ ▸ {exact_60} (+1 line)"),
            false,
        ),
        (
            "61 multi-byte chars truncated",
            format!("{over_60}\nsecond"),
            format!("▎ ▸ {exact_60}... (+1 line)"),
            true,
        ),
        (
            "leading blank line falls back to first non-empty line",
            "\nfirst real line\nsecond".to_owned(),
            "▎ ▸ first real line (+2 lines)".to_owned(),
            false,
        ),
    ];

    for (name, thinking, expected, expect_ellipsis) in cases {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("hi".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta(thinking));

        let screen = render_to_string(&app, 100, 12);
        let thinking_row = screen
            .lines()
            .find(|row| row.contains("▎ ▸"))
            .unwrap_or_else(|| panic!("{name}: missing collapsed thinking row:\n{screen}"));

        assert!(thinking_row.contains(&expected), "{name}:\n{screen}");
        assert_eq!(
            thinking_row.contains("..."),
            expect_ellipsis,
            "{name}:\n{screen}"
        );
        assert!(!screen.contains("second"), "{name}:\n{screen}");
    }
}

#[test]
fn render_running_tool_call_animates_spinner_for_builtin_presets() {
    let mut app = App::new("gemini-4-hydrogen");
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
    });

    for expected_frame in ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷", "⣾"] {
        let screen = render_to_string(&app, 80, 14);
        let expected = format!("▸ {expected_frame} bash");
        assert!(
            screen.contains(&expected),
            "expected `{expected}` in:\n{screen}"
        );
        app.tick_spinner();
    }

    let nerd_patch = load_builtin_tui_preset("nerd").expect("nerd preset");
    let nerd_cfg = resolve_tui_config(None, Some(&nerd_patch), &TuiConfigPatch::default());
    let mut nerd_app = App::new("gemini-4-hydrogen").with_tui_config(nerd_cfg);
    nerd_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_nerd".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
    });

    for expected_frame in [
        "\u{ee06}", "\u{ee07}", "\u{ee08}", "\u{ee09}", "\u{ee0a}", "\u{ee0b}", "\u{ee06}",
    ] {
        let screen = render_to_string(&nerd_app, 80, 14);
        let expected = format!("\u{f196} {expected_frame} bash");
        assert!(
            screen.contains(&expected),
            "expected `{expected}` in:\n{screen}"
        );
        nerd_app.tick_spinner();
    }

    let ascii_patch = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg = resolve_tui_config(None, Some(&ascii_patch), &TuiConfigPatch::default());
    let mut ascii_app = App::new("gemini-4-hydrogen").with_tui_config(ascii_cfg);
    ascii_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_2".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
    });

    for expected_frame in ["|", "/", "-", "\\", "|"] {
        let screen = render_to_string(&ascii_app, 80, 14);
        let expected = format!("> {expected_frame} bash");
        assert!(
            screen.contains(&expected),
            "expected `{expected}` in:\n{screen}"
        );
        ascii_app.tick_spinner();
    }
}

#[test]
fn render_custom_tool_running_glyph_stays_static_across_ticks() {
    let mut cfg = TuiConfig::default();
    cfg.glyphs.tool_running = Some(GlyphFrames::Single("*".into()));
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
    });
    app.upsert_subagent(SubagentStatus {
        id: "sub-1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("checking diff".into()),
    });

    for _ in 0..3 {
        let screen = render_to_string(&app, 80, 14);
        assert!(screen.contains("▸ * bash"), "screen:\n{screen}");
        assert!(
            screen.contains("* reviewer: checking diff"),
            "screen:\n{screen}"
        );
        app.tick_spinner();
    }
}

#[test]
fn render_custom_tool_running_frames_animate_independently_of_spinner() {
    let mut cfg = TuiConfig::default();
    cfg.glyphs.spinner = GlyphFrames::Frames(vec!["a".into(), "b".into()]);
    cfg.glyphs.tool_running = Some(GlyphFrames::Frames(vec![
        "◐".into(),
        "◓".into(),
        "◑".into(),
        "◒".into(),
    ]));
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
    });
    app.upsert_subagent(SubagentStatus {
        id: "sub-1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("checking diff".into()),
    });

    for (expected_spinner, expected_tool) in
        [("a", "◐"), ("b", "◓"), ("a", "◑"), ("b", "◒"), ("a", "◐")]
    {
        let screen = render_to_string(&app, 80, 14);
        assert!(
            screen.contains(&format!("{expected_spinner} Running bash...")),
            "expected activity spinner `{expected_spinner}` in:\n{screen}"
        );
        assert!(
            screen.contains(&format!("▸ {expected_tool} bash")),
            "expected tool spinner `{expected_tool}` in:\n{screen}"
        );
        assert!(
            screen.contains(&format!("{expected_tool} reviewer: checking diff")),
            "expected subagent spinner `{expected_tool}` in:\n{screen}"
        );
        app.tick_spinner();
    }
}
