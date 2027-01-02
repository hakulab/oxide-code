use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::{formatdoc, indoc};
use insta::assert_snapshot;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::message::{
    AttachmentSource, BackgroundNotification, BackgroundTaskNotification, ContentBlock, Message,
    MessageDisplay, SubagentNotification, SubagentNotificationStatus,
};
use ox_core::plugin::TaskFinalState;
use ox_core::subagent::TeammateState;
use ox_protocol::tui::TranscriptViewMode;
use ratatui::style::{Color, Modifier};

use super::{
    assert_cell_style, buffer_text, ctrl, key, render_buffer, render_snapshot,
    render_snapshot_matrix, render_to_string, row_text, test_app, type_text,
};
use crate::app::{App, AppAction};
use crate::render::hit_map::HitTarget;
use crate::style::config::{
    Density, GlyphFrames, MessagePrefix, TuiConfig, load_builtin_tui_preset, resolve_tui_config,
};
use crate::test_support::{plugin_task_started, shift, spawn_subagent_event};

#[test]
fn render_displays_transcript_entries_collapsible_tools_and_markdown() {
    let mut app = test_app();
    app.submit_user_message("check files\nline two".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta("reading repo".into()));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "Cargo.toml"}),
        summary: None,
    });
    app.set_turn_started_at(None);

    let running = render_snapshot(&app, 90, 16);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "first line\nsecond line".into(),
        is_error: false,
        display: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "bash".into(),
        content: "permission denied".into(),
        is_error: true,
        display: None,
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

    let compact = render_snapshot(&app, 90, 24);

    app.handle_key(ctrl('o'));
    let expanded = render_snapshot(&app, 90, 28);

    assert_snapshot!(render_snapshot_matrix([
        ("running", running),
        ("compact", compact),
        ("expanded", expanded),
    ]));
}

#[test]
fn render_reflects_input_and_scroll_offset() {
    let mut app = test_app();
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

    for _ in 0..8 {
        app.handle_key(key(KeyCode::PageUp));
    }
    let top_screen = render_to_string(&app, 80, 10);
    assert!(top_screen.contains("msg-0"));
}

#[test]
fn render_reuses_markdown_cache_and_scrolls_wrapped_lines() {
    let mut app = test_app();
    app.submit_user_message("hi".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        "First closed paragraph\n\nSecond line with enough words to wrap onto multiple visual rows in a narrow viewport TAIL_MARKER".into(),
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
fn render_displays_hidden_turns_divider_after_clear_screen() {
    let mut app = test_app();
    for i in 1..=3 {
        app.submit_user_message(format!("turn-{i}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(format!("reply-{i}")));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }

    app.clear_screen(None);
    let one = render_snapshot(&app, 80, 16);

    app.clear_screen(Some(1));
    let two = render_snapshot(&app, 80, 16);

    app.clear_screen(Some(0));
    let all = render_snapshot(&app, 80, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("one", one),
        ("two", two),
        ("all", all),
    ]));
}

#[test]
fn render_message_styles_cover_all_variants() {
    let cases = [
        ("accent_bar", MessagePrefix::rail("▎ ")),
        ("prompt", MessagePrefix::simple("❯ ")),
    ];

    let sections = cases.into_iter().map(|(name, user_prefix)| {
        let mut cfg = TuiConfig::default();
        cfg.chrome.prefixes.user = user_prefix;

        let mut app = test_app().with_tui_config(cfg);
        app.submit_user_message("hello\nline two".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta("plan".into()));
        app.apply_agent_event(AgentEvent::TextDelta("reply".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 1,
            messages: Vec::new(),
        });

        (name, render_snapshot(&app, 80, 22))
    });

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_density_controls_entry_spacing() {
    let cases = [("compact", Density::Compact), ("normal", Density::Normal)];

    let sections = cases.into_iter().map(|(name, density)| {
        let mut cfg = TuiConfig::default();
        cfg.chrome.density = density;

        let mut app = test_app().with_tui_config(cfg);
        app.submit_user_message("first".into(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta("second".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });

        (name, render_snapshot(&app, 60, 14))
    });

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_prefixes_match_builtin_presets_for_all_roles() {
    for (preset_name, user_pfx, think_pfx, sys_pfx) in [
        ("default", "❯ ", "▎ ", "· "),
        ("ascii", "> ", "| ", "- "),
        ("nerd", "❯ ", "▎ ", "· "),
    ] {
        let preset = load_builtin_tui_preset(preset_name).expect("preset should load");
        let cfg =
            resolve_tui_config(None, Some(&preset), &toml::Table::new()).expect("resolve preset");
        let mut app = test_app().with_tui_config(cfg);
        app.submit_user_message("u1\nu2".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta("t1\nt2".into()));
        app.apply_agent_event(AgentEvent::TextDelta("a1".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 1,
            messages: Vec::new(),
        });
        app.handle_key(ctrl('o'));

        let screen = render_snapshot(&app, 80, 22);
        assert!(
            screen.lines().any(|line| line == format!("{user_pfx}u1")),
            "{preset_name} user first:\n{screen}"
        );
        assert!(
            screen.lines().any(|line| line == "  u2"),
            "{preset_name} user continuation:\n{screen}"
        );
        assert!(
            screen.lines().any(|line| line == format!("{think_pfx}t1")),
            "{preset_name} thinking first:\n{screen}"
        );
        assert!(
            screen.lines().any(|line| line == format!("{think_pfx}t2")),
            "{preset_name} thinking continuation:\n{screen}"
        );
        assert!(
            screen.lines().any(|line| line == "a1"),
            "{preset_name} assistant flush-left:\n{screen}"
        );
        assert!(
            screen
                .lines()
                .any(|line| line == format!("{sys_pfx}max turns (1) reached")),
            "{preset_name} system first:\n{screen}"
        );
    }
}

#[test]
fn render_assistant_prefix_styles_gutter_wraps_markdown_and_invalidates_cache() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.prefixes.assistant = MessagePrefix::detailed("ox> ", "│ ");
    let mut app = test_app().with_tui_config(cfg);
    let theme = app.theme().clone();
    app.submit_user_message("hi".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            Intro paragraph with enough words to wrap onto a second line.

            | ColA | ColB |
            | ---- | ---- |
            | val1 | val2 |

            ```rust
            let x = 1;
            ```
        "}
        .into(),
    ));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    let buf = render_buffer(&app, 44, 24);
    let first_row = (0..24)
        .find(|&y| buf[(0, y)].symbol() == "o" && buf[(2, y)].symbol() == ">")
        .expect("assistant first row should start with `ox> `");
    assert_eq!(
        buf[(0, first_row)].style().fg,
        theme.message.assistant_prefix.fg
    );
    assert_eq!(
        buf[(0, first_row)].style().add_modifier,
        theme.message.assistant_prefix.add_modifier
    );

    let screen = render_snapshot(&app, 44, 24);
    let assistant_rows: Vec<&str> = screen
        .lines()
        .skip_while(|line| !line.starts_with("ox> "))
        .take_while(|line| !line.starts_with('─'))
        .filter(|line| !line.is_empty())
        .collect();
    assert!(assistant_rows.len() >= 6, "rows:\n{screen}");
    assert!(assistant_rows[0].starts_with("ox> "));
    for row in &assistant_rows[1..] {
        assert!(
            *row == "│" || row.starts_with("│ "),
            "expected continuation rail `│ ` on row `{row}`:\n{screen}"
        );
        assert!(
            unicode_width::UnicodeWidthStr::width(*row) <= 44,
            "row `{row}` exceeded viewport width 44:\n{screen}"
        );
    }

    let mut wide_cfg = TuiConfig::default();
    wide_cfg.chrome.prefixes.assistant = MessagePrefix::simple("");
    app = app.with_tui_config(wide_cfg);
    let unprefixed = render_snapshot(&app, 44, 24);
    assert!(
        unprefixed
            .lines()
            .any(|line| line.starts_with("Intro paragraph")),
        "unprefixed assistant should start at column 0:\n{unprefixed}"
    );
}

#[test]
fn render_preserves_accent_bar_on_wrapped_user_and_thinking_lines() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.prefixes.user = MessagePrefix::rail("▎ ");
    let mut app = test_app().with_tui_config(cfg);
    app.submit_user_message(
        "alpha beta gamma delta epsilon zeta eta theta".into(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "first second third fourth fifth sixth seventh".into(),
    ));
    app.set_turn_started_at(None);

    assert_snapshot!(render_snapshot(&app, 24, 16));
}

#[test]
fn render_empty_prefixes_align_strictly_flush_left_across_all_roles() {
    let mut cfg = TuiConfig::default();
    cfg.chrome.prefixes.user = MessagePrefix::simple("");
    cfg.chrome.prefixes.thinking = MessagePrefix::simple("");
    cfg.chrome.prefixes.assistant = MessagePrefix::simple("");
    cfg.chrome.prefixes.system = MessagePrefix::simple("");

    let mut app = test_app().with_tui_config(cfg);
    app.submit_user_message("user-first\nuser-second".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "think-first\nthink-second".into(),
    ));
    app.apply_agent_event(AgentEvent::TextDelta(
        "assistant-first\n\nassistant-second".into(),
    ));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::MaxTurnsReached,
        turns: 1,
        messages: Vec::new(),
    });
    app.handle_key(ctrl('o'));

    let screen = render_snapshot(&app, 60, 22);
    for expected in [
        "user-first",
        "user-second",
        "think-first",
        "think-second",
        "assistant-first",
        "assistant-second",
        "max turns (1) reached",
    ] {
        assert!(
            screen.lines().any(|line| line == expected),
            "expected column-0 row `{expected}` with zero leading spaces:\n{screen}"
        );
    }
}

#[test]
fn render_collapses_multiline_thinking_until_expanded_with_ctrl_o() {
    let cases = [
        (
            "prompt_plural",
            MessagePrefix::simple("❯ "),
            indoc! {"
                step one
                step two
                step three"
            },
        ),
        (
            "accent_bar_singular",
            MessagePrefix::rail("▎ "),
            indoc! {"
                first line
                second line"
            },
        ),
    ];

    let sections = cases.into_iter().flat_map(|(name, user_prefix, thinking)| {
        let mut cfg = TuiConfig::default();
        cfg.chrome.prefixes.user = user_prefix;
        let mut app = test_app().with_tui_config(cfg);
        app.submit_user_message("inspect workspace".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta(thinking.to_owned()));
        app.apply_agent_event(AgentEvent::TextDelta("done".into()));
        app.set_turn_started_at(None);

        let collapsed = render_snapshot(&app, 80, 16);

        app.handle_key(ctrl('o'));
        let expanded = render_snapshot(&app, 80, 18);

        [
            (format!("{name}_collapsed"), collapsed),
            (format!("{name}_expanded"), expanded),
        ]
    });

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_trims_trailing_blank_lines_in_thinking_blocks() {
    let mut app = test_app();
    app.submit_user_message("hi".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta("step one\n\n  \n".into()));
    app.apply_agent_event(AgentEvent::TextDelta("done".into()));
    app.set_turn_started_at(None);

    assert_snapshot!(render_snapshot(&app, 60, 14));
}

#[test]
fn render_collapsed_thinking_renders_inline_markdown_and_skips_blank_or_syntax_only_lines() {
    let cases = [
        CollapsedThinkingCase::new(
            "bold_code_italic_link",
            "**Inspect** `Cargo.toml` and *verify* [docs](https://example.com)\nline two",
            Some("line two"),
            "▸ Inspect Cargo.toml and verify docs (+1 line)",
        ),
        CollapsedThinkingCase::new(
            "heading",
            "# Investigate layout\ndetails",
            Some("details"),
            "▸ Investigate layout (+1 line)",
        ),
        CollapsedThinkingCase::new(
            "indented_markdown",
            "    **bold**\nsecond",
            Some("second"),
            "▸ bold (+1 line)",
        ),
        CollapsedThinkingCase::new(
            "trimmed_inline_code_spaces",
            "`  foo`\nsecond",
            Some("second"),
            "▸ foo (+1 line)",
        ),
        CollapsedThinkingCase::new(
            "trimmed_link_spaces",
            "[ docs ](https://example.com)\nsecond",
            Some("second"),
            "▸ docs (+1 line)",
        ),
        CollapsedThinkingCase::new(
            "leading_blank",
            "\nfirst real line\nsecond",
            Some("second"),
            "▸ first real line (+2 lines)",
        ),
        CollapsedThinkingCase::new(
            "syntax_only_rule_first_line",
            "---\nreal thought",
            None,
            "▸ real thought (+1 line)",
        ),
        CollapsedThinkingCase::new(
            "syntax_only_bold_spaces",
            "** **\nactual plan\nmore",
            Some("more"),
            "▸ actual plan (+2 lines)",
        ),
        CollapsedThinkingCase::new(
            "whitespace_only_inline_code",
            "` `\nactual plan",
            None,
            "▸ actual plan (+1 line)",
        ),
        CollapsedThinkingCase::new(
            "all_syntax_only_fallback",
            "---\n***",
            None,
            "▸ ... (+1 line)",
        ),
    ];

    assert_collapsed_thinking_cases(&cases);
}

#[test]
fn render_collapsed_thinking_truncates_utf8_ascii_and_cjk_previews() {
    let fifty_nine_e = "é".repeat(59);
    let sixty_e = "é".repeat(60);
    let seventy = "a".repeat(70);
    let fifty_nine = "a".repeat(59);
    let fifty_seven = "a".repeat(57);
    let thirty_one_cjk = "你".repeat(31);
    let twenty_nine_cjk = "你".repeat(29);

    let cases = [
        CollapsedThinkingCase::new(
            "exact_60_utf8",
            format!("{sixty_e}\nsecond"),
            Some("second"),
            format!("▸ {sixty_e} (+1 line)"),
        ),
        CollapsedThinkingCase::new(
            "over_60_utf8",
            format!("{sixty_e}é\nsecond"),
            Some("second"),
            format!("▸ {fifty_nine_e}… (+1 line)"),
        ),
        CollapsedThinkingCase::new(
            "over_60_bold",
            format!("**{seventy}**\nsecond"),
            Some("second"),
            format!("▸ {fifty_nine}… (+1 line)"),
        ),
        CollapsedThinkingCase::new(
            "over_60_ascii_preset",
            format!("{seventy}\nsecond"),
            Some("second"),
            format!("> {fifty_seven}... (+1 line)"),
        )
        .with_preset("ascii", "> "),
        CollapsedThinkingCase::new(
            "over_60_cjk",
            format!("{thirty_one_cjk}\nsecond"),
            Some("second"),
            format!("▸ {twenty_nine_cjk}… (+1 line)"),
        ),
    ];

    assert_collapsed_thinking_cases(&cases);
}

#[test]
fn render_collapsed_thinking_aligns_gutter_with_collapsed_tool_calls() {
    for (name, marker) in [("default", "▸"), ("custom_ascii_brackets", "[+]")] {
        let mut cfg = TuiConfig::default();
        cfg.glyphs.tool_collapsed = marker.to_owned();
        let mut app = test_app().with_tui_config(cfg);
        let theme = app.theme().clone();
        app.submit_user_message("check".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta("step one\nstep two".into()));
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "Cargo.toml"}),
            summary: None,
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "ok".into(),
            is_error: false,
            display: None,
        });
        app.set_turn_started_at(None);

        let screen = render_snapshot(&app, 80, 16);
        let expected_prefix = format!("{marker} ");
        let thinking_row = screen
            .lines()
            .find(|line| line.contains("step one (+1 line)"))
            .unwrap_or_else(|| panic!("{name}: missing collapsed thinking row:\n{screen}"));
        let tool_row = screen
            .lines()
            .find(|line| line.contains("read") && line.contains("Cargo.toml"))
            .unwrap_or_else(|| panic!("{name}: missing collapsed tool row:\n{screen}"));

        assert!(
            thinking_row.starts_with(&expected_prefix),
            "{name}: collapsed thinking should start at col 0 with `{expected_prefix}`, got `{thinking_row}`"
        );
        assert!(
            tool_row.starts_with(&expected_prefix),
            "{name}: collapsed tool should start at col 0 with `{expected_prefix}`, got `{tool_row}`"
        );

        let buf = render_buffer(&app, 80, 16);
        let thinking_y = (0..16)
            .find(|&y| row_text(&buf, y).contains("step one (+1 line)"))
            .expect("thinking row y");
        assert_eq!(buf[(0, thinking_y)].style().fg, theme.chrome.muted.fg);
        assert_eq!(
            buf[(0, thinking_y)].style().add_modifier,
            theme.chrome.muted.add_modifier
        );
    }
}

#[test]
fn render_collapsed_thinking_styles_inline_markdown_and_truncated_ellipsis() {
    let app = collapsed_thinking_app("**Bold** `code` [link](https://example.com)\nsecond", None);
    let theme = app.theme().clone();

    let buf = render_buffer(&app, 80, 12);

    let y = (0..12)
        .find(|&row| buf[(0, row)].symbol() == "▸")
        .expect("collapsed thinking row");
    assert_eq!(buf[(0, y)].style().fg, theme.chrome.muted.fg);
    assert_eq!(
        buf[(0, y)].style().add_modifier,
        theme.chrome.muted.add_modifier
    );
    assert_eq!(buf[(2, y)].symbol(), "B");
    assert!(
        buf[(2, y)].style().add_modifier.contains(Modifier::BOLD),
        "expected BOLD on `B` of Bold"
    );
    assert_eq!(buf[(7, y)].symbol(), "c");
    assert_eq!(buf[(7, y)].style().fg, theme.markdown.inline_code.fg);
    assert_eq!(buf[(7, y)].bg, Color::Reset);
    assert!(
        !buf[(7, y)].style().add_modifier.contains(Modifier::ITALIC),
        "inline code in thinking summary should not be italic"
    );
    assert_eq!(buf[(12, y)].symbol(), "l");
    assert_eq!(buf[(12, y)].style().fg, theme.markdown.link.fg);
    assert_eq!(buf[(12, y)].bg, Color::Reset);
    assert!(
        !buf[(12, y)]
            .style()
            .add_modifier
            .contains(Modifier::UNDERLINED),
        "link in thinking summary should not be underlined"
    );

    let seventy = "a".repeat(70);
    let truncated_thinking = format!("**{seventy}**\nsecond");
    let truncated_app = collapsed_thinking_app(&truncated_thinking, None);

    let truncated_buf = render_buffer(&truncated_app, 100, 12);

    let ty = (0..12)
        .find(|&row| truncated_buf[(0, row)].symbol() == "▸")
        .expect("truncated collapsed thinking row");
    assert_eq!(truncated_buf[(0, ty)].style().fg, theme.chrome.muted.fg);
    assert_eq!(
        truncated_buf[(0, ty)].style().add_modifier,
        theme.chrome.muted.add_modifier
    );
    assert_eq!(truncated_buf[(2, ty)].symbol(), "a");
    assert!(
        truncated_buf[(2, ty)]
            .style()
            .add_modifier
            .contains(Modifier::BOLD),
        "first truncated preview cell should be BOLD"
    );
    assert_eq!(truncated_buf[(60, ty)].symbol(), "a");
    assert!(
        truncated_buf[(60, ty)]
            .style()
            .add_modifier
            .contains(Modifier::BOLD),
        "last truncated preview cell should be BOLD"
    );
    assert_eq!(truncated_buf[(61, ty)].symbol(), "…");
    assert_eq!(
        truncated_buf[(61, ty)].style().fg,
        theme.message.thinking_body.fg
    );
    assert_eq!(
        truncated_buf[(61, ty)].style().add_modifier,
        theme.message.thinking_body.add_modifier
    );
    assert!(
        !truncated_buf[(61, ty)]
            .style()
            .add_modifier
            .contains(Modifier::BOLD),
        "ellipsis cell should not inherit BOLD from truncated span"
    );
}

#[test]
fn render_collapsed_thinking_wraps_with_gutter_indent_and_narrow_fallback() {
    for (name, marker, expected_indent) in [
        ("default_marker", "▸", "  "),
        ("multi_column_marker", "[+]", "    "),
    ] {
        let mut cfg = TuiConfig::default();
        cfg.glyphs.tool_collapsed = marker.to_owned();
        let app = collapsed_thinking_app("alpha beta gamma delta epsilon\nsecond", Some(cfg));

        let wrapped = render_snapshot(&app, 24, 14);

        let lines: Vec<&str> = wrapped.lines().collect();
        let expected_prefix = format!("{marker} ");
        let start_idx = lines
            .iter()
            .position(|row| row.starts_with(&expected_prefix))
            .unwrap_or_else(|| {
                panic!("{name}: missing wrapped collapsed thinking row:\n{wrapped}")
            });
        let continuation = lines[start_idx + 1];
        assert!(
            continuation.starts_with(expected_indent)
                && !continuation[expected_indent.len()..].starts_with(' '),
            "{name}: expected continuation indent `{expected_indent}`, got `{continuation}`:\n{wrapped}"
        );
    }

    // With default marker `"▸"`, `indent_width` is 2, so `width == 4` hits the
    // `width <= indent_width + 2` fallback and wraps without leading gutter spaces.
    let narrow_app = collapsed_thinking_app("beta\nsecond", None);

    let narrow = render_snapshot(&narrow_app, 4, 16);

    let narrow_lines: Vec<&str> = narrow.lines().collect();
    assert!(
        narrow_lines.contains(&"beta"),
        "narrow fallback should render wrapped preview text flush-left without gutter indent:\n{narrow}"
    );
}

#[test]
fn render_tool_calls_cover_collapsed_and_expanded_states() {
    let cases = [("collapsed", false), ("expanded", true)];

    let sections = cases.into_iter().map(|(name, expanded)| {
        let mut app = test_app();
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "scan".into(),
            arguments: serde_json::json!({"k": 1}),
            summary: None,
        });
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c2".into(),
            name: "read".into(),
            arguments: serde_json::json!({"p": "a"}),
            summary: None,
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c2".into(),
            name: "read".into(),
            content: "out1\nout2".into(),
            is_error: false,
            display: None,
        });
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c3".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"cmd": "ls"}),
            summary: None,
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c3".into(),
            name: "bash".into(),
            content: "err1\nerr2".into(),
            is_error: true,
            display: None,
        });

        if expanded {
            app.handle_key(ctrl('o'));
        }
        app.set_turn_started_at(None);

        (name, render_snapshot(&app, 80, 32))
    });

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_tool_header_styles_marker_muted_and_status_semantic() {
    let mut app = test_app();
    let theme = app.theme().clone();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    app.set_turn_started_at(None);

    let buf = render_buffer(&app, 80, 16);
    let row = (0..16)
        .find(|&y| buf[(0, y)].symbol() == "▸")
        .expect("tool header row");

    assert_eq!(buf[(0, row)].style().fg, theme.chrome.muted.fg);
    assert_eq!(
        buf[(0, row)].style().add_modifier,
        theme.chrome.muted.add_modifier
    );
    assert_eq!(buf[(1, row)].symbol(), " ");
    assert_eq!(buf[(2, row)].symbol(), "✓");
    assert_eq!(buf[(2, row)].style().fg, theme.tool.ok.fg);
    assert_eq!(
        buf[(2, row)].style().add_modifier,
        theme.tool.ok.add_modifier
    );
    assert_eq!(buf[(4, row)].symbol(), "r");
    assert_eq!(buf[(4, row)].style().fg, theme.tool.ok.fg);
}

#[test]
fn render_running_tool_call_animates_spinner_for_builtin_presets() {
    let cases: &[(&str, Option<&str>, &str, &[&str])] = &[
        (
            "default",
            None,
            "▸",
            &["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷", "⣾"],
        ),
        (
            "nerd",
            Some("nerd"),
            "\u{f196}",
            &[
                "\u{ee06}", "\u{ee07}", "\u{ee08}", "\u{ee09}", "\u{ee0a}", "\u{ee0b}", "\u{ee06}",
            ],
        ),
        ("ascii", Some("ascii"), ">", &["|", "/", "-", "\\", "|"]),
    ];

    for &(name, preset, marker, expected_frames) in cases {
        let mut app = test_app();
        if let Some(preset_name) = preset {
            let preset_table = load_builtin_tui_preset(preset_name).expect("built-in preset");
            let cfg = resolve_tui_config(None, Some(&preset_table), &toml::Table::new())
                .expect("resolve built-in preset");
            app = app.with_tui_config(cfg);
        }
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: format!("call_{name}"),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "cargo test" }),
            summary: None,
        });

        for expected_frame in expected_frames {
            let screen = render_to_string(&app, 80, 14);
            let expected = format!("{marker} {expected_frame} bash");
            assert!(
                screen.contains(&expected),
                "{name}: expected `{expected}` in:\n{screen}"
            );
            app.tick_spinner();
        }
    }
}

#[test]
fn render_custom_tool_running_glyph_stays_static_across_ticks() {
    let mut cfg = TuiConfig::default();
    cfg.glyphs.tool_running = Some(GlyphFrames::Single("*".into()));
    let mut app = test_app().with_tui_config(cfg);
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        summary: None,
    });
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "checking diff",
        TeammateState::Running,
    ));

    for _ in 0..3 {
        let screen = render_to_string(&app, 80, 14);
        assert!(screen.contains("▸ * bash"), "screen:\n{screen}");
        assert!(
            screen.contains("* reviewer · checking diff") && screen.contains("  0s"),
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
    let mut app = test_app().with_tui_config(cfg);
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        summary: None,
    });
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "checking diff",
        TeammateState::Running,
    ));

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
            screen.contains(&format!("{expected_tool} reviewer · checking diff"))
                && screen.contains("  0s"),
            "expected subagent spinner `{expected_tool}` in:\n{screen}"
        );
        app.tick_spinner();
    }
}

#[test]
fn render_clamps_upward_scroll_overshoot_for_transcript_and_side_chat() {
    let mut app = test_app();
    for idx in 0..10 {
        app.push_system_message(format!("entry {idx}"));
    }

    for _ in 0..20 {
        app.handle_key(key(KeyCode::PageUp));
    }
    assert!(app.scroll() > 20, "expected raw overshoot before render");

    _ = render_buffer(&app, 80, 14);
    let clamped = app.scroll();
    assert!(
        clamped < 20,
        "render must clamp main transcript scroll to max_scroll, got {clamped}"
    );
    app.handle_key(shift(KeyCode::Down));
    assert_eq!(app.scroll(), clamped.saturating_sub(1));

    app.open_side_chat(None, "Clamp test".into(), Vec::new(), 0);
    for idx in 0..6 {
        app.push_side_system_message(format!("side {idx}"));
    }
    for _ in 0..20 {
        app.handle_key(key(KeyCode::PageUp));
    }
    let side_raw = app.side_chat().expect("side").scroll.offset();
    assert!(side_raw > 20, "expected raw side overshoot before render");

    _ = render_buffer(&app, 120, 14);
    let side_clamped = app.side_chat().expect("side").scroll.offset();
    assert!(
        side_clamped < side_raw,
        "render must clamp side chat scroll to max_scroll, got {side_clamped}"
    );
}

#[test]
fn render_compaction_summary_card_toggles_via_ctrl_o_and_mouse_click() {
    let summary_meta = ox_core::compaction::CompactionMetadata {
        summary: indoc! {"
            Migrated parser to zero-copy slices.

            - Updated lexer tokens
            - Kept public API stable"
        }
        .to_owned(),
        archived_session_id: Some("session-42".into()),
        archived_seq_range: Some((1, 12)),
        ..ox_core::compaction::CompactionMetadata::default()
    };
    let summary_msg = Message::user(ox_core::compaction::render_compaction_summary(
        &summary_meta,
    ))
    .with_compaction(summary_meta);
    let mut app = test_app().with_messages(vec![
        summary_msg,
        Message::user("follow-up question"),
        Message::assistant("follow-up answer"),
    ]);

    let collapsed = render_to_string(&app, 96, 16);

    assert!(!app.expanded());
    assert!(
        collapsed.contains("▸") && collapsed.contains("Compaction summary"),
        "collapsed card should show fold marker and header:\n{collapsed}"
    );
    assert!(
        collapsed.contains("Migrated parser to zero-copy slices."),
        "collapsed card should show single-line summary preview:\n{collapsed}"
    );
    assert!(
        collapsed.contains("seq 1..=12")
            && collapsed.contains("ox sessions show session-42 --full")
            && collapsed.contains("Ctrl+O or click to expand"),
        "collapsed card should show seq badge, archival pointer, and expand hint:\n{collapsed}"
    );
    assert!(
        !collapsed.contains("Updated lexer tokens"),
        "collapsed card should hide detailed summary body:\n{collapsed}"
    );

    let hit_row = (0..16)
        .find(|&row| {
            app.hit_map().borrow().hit_test(4, row) == Some(HitTarget::TranscriptToggleEntry(0))
        })
        .expect("compaction summary card should register TranscriptToggleEntry(0) hit target");

    app.handle_key(ctrl('o'));
    let expanded = render_to_string(&app, 96, 18);

    assert!(app.expanded());
    assert!(app.is_entry_expanded(0));
    assert!(
        expanded.contains("▾") && expanded.contains("Compaction summary"),
        "expanded card should show expanded marker and header:\n{expanded}"
    );
    assert!(
        expanded.contains("Updated lexer tokens") && expanded.contains("Kept public API stable"),
        "expanded card should render full summary body:\n{expanded}"
    );
    assert!(
        expanded.contains("ox sessions show session-42 --full"),
        "expanded card should retain archival pointer hint:\n{expanded}"
    );

    let click_down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4,
        row: hit_row,
        modifiers: KeyModifiers::NONE,
    };
    let click_up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: 4,
        row: hit_row,
        modifiers: KeyModifiers::NONE,
    };

    assert_eq!(app.handle_mouse(click_down), None);
    assert_eq!(app.handle_mouse(click_up), None);
    assert!(
        !app.is_entry_expanded(0),
        "clicking the compaction summary card should collapse it"
    );
    assert!(
        app.expanded(),
        "clicking a single entry must not flip the global default expand state"
    );

    let without_pointer_meta = ox_core::compaction::CompactionMetadata {
        summary: "In-memory compaction without SQLite archive.".into(),
        ..ox_core::compaction::CompactionMetadata::default()
    };
    let without_pointer = test_app().with_messages(vec![
        Message::user(ox_core::compaction::render_compaction_summary(
            &without_pointer_meta,
        ))
        .with_compaction(without_pointer_meta),
    ]);

    let no_ptr_screen = render_to_string(&without_pointer, 96, 12);

    assert!(
        no_ptr_screen.contains("Compaction summary")
            && no_ptr_screen.contains("Ctrl+O or click to expand"),
        "in-memory summary card should render fallback expand hint:\n{no_ptr_screen}"
    );
}

#[test]
fn render_recap_card_is_read_only_and_does_not_mutate_history() {
    let mut app = test_app();
    _ = app.submit_user_message("audit cache invalidation".into(), Vec::new());
    let before = app.messages().to_vec();

    app.push_recap_card(indoc! {"
        - Goal: audit cache invalidation
        - Next: verify TTL behavior"
    });

    assert_eq!(app.messages(), before.as_slice());
    let screen = render_to_string(&app, 80, 14);
    assert!(
        screen.contains("Session recap") && screen.contains("read-only"),
        "expected read-only Session recap header in:\n{screen}"
    );
    assert!(
        screen.contains("Goal: audit cache invalidation")
            && screen.contains("Next: verify TTL behavior"),
        "expected recap body in:\n{screen}"
    );
}

#[test]
fn render_shows_only_retained_turns_after_rewind_and_clear() {
    let mut app = test_app().with_messages(vec![
        Message::user("first prompt"),
        Message::assistant("**First reply**"),
        Message::user("second prompt"),
        Message::assistant("**Second reply**"),
    ]);
    let before = render_to_string(&app, 80, 20);
    assert!(before.contains("First reply") && before.contains("Second reply"));

    assert_eq!(app.apply_rewind(1, false).as_deref(), Some("second prompt"));
    let rewound = render_to_string(&app, 80, 20);
    assert!(rewound.contains("First reply"));
    assert!(!rewound.contains("second prompt") && !rewound.contains("Second reply"));

    app.set_input("/clear".to_owned());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Clear));
    app.clear_transcript();
    let cleared = render_to_string(&app, 80, 20);
    assert!(!cleared.contains("first prompt") && !cleared.contains("First reply"));

    app.submit_user_message("new prompt".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("**Fresh reply**".into()));
    let fresh = render_to_string(&app, 80, 20);
    assert!(fresh.contains("Fresh reply") && !fresh.contains("First reply"));
}

#[test]
fn transcript_and_composer_sanitize_escape_sequences_and_keep_tab_cursor_aligned() {
    let mut app = test_app();
    _ = app.submit_user_message(
        "hello \x1b[31muser\x1b[0m\x1b]52;c;ZGF0YQ==\x07\tok".into(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "\x1b]0;pwn\x07first\tthought\nsecond\x1b[32m line\x1b[0m".into(),
    ));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    app.push_system_message("sys \x1bP+q544e\x1b\\\x07note");

    let collapsed = render_to_string(&app, 80, 14);
    assert!(
        !collapsed.chars().any(|c| c.is_control() && c != '\n'),
        "rendered transcript must not contain control chars:\n{collapsed}"
    );
    assert!(
        collapsed.contains("hello user    ok"),
        "user entry:\n{collapsed}"
    );
    assert!(
        collapsed.contains("first    thought (+1 line)"),
        "collapsed thinking preview:\n{collapsed}"
    );
    assert!(collapsed.contains("sys note"), "system entry:\n{collapsed}");

    app.set_expanded(true);
    let expanded = render_to_string(&app, 80, 14);
    assert!(
        !expanded.chars().any(|c| c.is_control() && c != '\n'),
        "expanded transcript must not contain control chars:\n{expanded}"
    );
    assert!(
        expanded.contains("second line"),
        "expanded thinking:\n{expanded}"
    );

    app.handle_paste("a\x1b[31m\tb".into());
    assert_eq!(app.input(), "a\tb");
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).expect("test terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("draw composer");
    let composer_screen = crate::test_support::buffer_text(terminal.backend().buffer());
    assert!(
        !composer_screen.chars().any(|c| c.is_control() && c != '\n'),
        "composer must not emit control chars:\n{composer_screen}"
    );
    assert!(
        composer_screen.contains("a    b"),
        "composer should expand tabs to four spaces:\n{composer_screen}"
    );
    let cursor = terminal.get_cursor_position().expect("cursor position");
    let prompt_width = u16::try_from(unicode_width::UnicodeWidthStr::width(
        app.tui_config().input.prompt.as_str(),
    ))
    .expect("prompt width");
    assert_eq!(
        cursor.x,
        prompt_width + 6,
        "cursor after `a\\tb` must align after `a    b`"
    );
}

struct CollapsedThinkingCase {
    name: &'static str,
    preset: Option<&'static str>,
    prefix: &'static str,
    thinking: String,
    hidden_line: Option<&'static str>,
    expected_row: String,
}

impl CollapsedThinkingCase {
    fn new(
        name: &'static str,
        thinking: impl Into<String>,
        hidden_line: Option<&'static str>,
        expected_row: impl Into<String>,
    ) -> Self {
        Self {
            name,
            preset: None,
            prefix: "▸ ",
            thinking: thinking.into(),
            hidden_line,
            expected_row: expected_row.into(),
        }
    }

    const fn with_preset(mut self, preset: &'static str, prefix: &'static str) -> Self {
        self.preset = Some(preset);
        self.prefix = prefix;
        self
    }
}

fn assert_collapsed_thinking_cases(cases: &[CollapsedThinkingCase]) {
    for case in cases {
        let name = case.name;
        let cfg = case.preset.map(|preset_name| {
            let table = load_builtin_tui_preset(preset_name).expect("built-in preset");
            resolve_tui_config(None, Some(&table), &toml::Table::new()).expect("resolve preset")
        });
        let app = collapsed_thinking_app(&case.thinking, cfg);

        let screen = render_snapshot(&app, 100, 12);

        if let Some(hidden) = case.hidden_line {
            assert!(!screen.contains(hidden), "{name}:\n{screen}");
        }
        let thinking_row = screen
            .lines()
            .find(|row| row.starts_with(case.prefix) && row.contains("(+"))
            .unwrap_or_else(|| panic!("{name}: missing collapsed thinking row:\n{screen}"));
        assert_eq!(thinking_row, case.expected_row, "{name}");
    }
}

fn collapsed_thinking_app(thinking: &str, cfg: Option<TuiConfig>) -> App {
    let mut app = match cfg {
        Some(cfg) => test_app().with_tui_config(cfg),
        None => test_app(),
    };
    app.submit_user_message("hi".into(), Vec::new());
    app.set_turn_started_at(None);
    app.apply_agent_event(AgentEvent::ThinkingDelta(thinking.to_owned()));
    app
}

#[test]
fn tier1_inline_disclosure_bounds_thinking_and_remaps_compaction_summary_code_hits() {
    let mut thinking_app = test_app();
    let thoughts = (1..=25)
        .map(|i| format!("thought-step-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    thinking_app.apply_agent_event(AgentEvent::ThinkingDelta(thoughts));
    thinking_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    thinking_app.set_expanded(true);

    let thinking_view = render_to_string(&thinking_app, 80, 28);
    assert!(thinking_view.contains("thought-step-01") && thinking_view.contains("thought-step-08"));
    assert!(!thinking_view.contains("thought-step-12"));
    assert!(thinking_view.contains("thought-step-20") && thinking_view.contains("thought-step-25"));
    assert!(thinking_view.contains("… 11 lines omitted"));
    assert!(thinking_view.contains("[Show all 25 lines]"));

    let mid_tail = (7..=16)
        .map(|i| format!("mid-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let summary_md = formatdoc! {"
        ```rs
        fn head_code() {{}}
        ```

        mid-01
        mid-02
        mid-03
        mid-04
        mid-05
        mid-06
        ```rs
        fn omitted_middle() {{}}
        ```

        {mid_tail}

        ```rs
        fn tail_code() {{}}
        ```"
    };
    let summary_meta = ox_core::compaction::CompactionMetadata {
        summary: summary_md,
        ..ox_core::compaction::CompactionMetadata::default()
    };
    let wrapped_summary = ox_core::compaction::render_compaction_summary(&summary_meta);

    let mut compact_app = test_app().with_messages_and_compaction(
        vec![Message::user(wrapped_summary).with_compaction(summary_meta)],
        true,
    );
    compact_app.set_expanded(true);

    let buf = render_buffer(&compact_app, 80, 28);
    let rendered = crate::test_support::buffer_text(&buf);
    assert!(rendered.contains("fn head_code() {}"));
    assert!(!rendered.contains("fn omitted_middle() {}"));
    assert!(rendered.contains("fn tail_code() {}"));
    assert!(rendered.contains("lines omitted"));
    assert!(rendered.contains("[Show all"));

    let copy_label = compact_app.tui_config().glyphs.code_copy_label();
    let mut copy_clicks = Vec::new();
    for y in 0..buf.area.height {
        let row = crate::test_support::row_text(&buf, y);
        if let Some(byte_idx) = row.find(copy_label.as_ref()) {
            let col = u16::try_from(unicode_width::UnicodeWidthStr::width(&row[..byte_idx]))
                .expect("col fits in u16");
            assert_eq!(
                compact_app.handle_mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: col,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                }),
                None
            );
            if let Some(AppAction::CopyCodeBlock { block, text }) =
                compact_app.handle_mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: col,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                })
            {
                copy_clicks.push((block.block_idx, text));
            }
        }
    }
    assert_eq!(
        copy_clicks,
        vec![
            (0, "fn head_code() {}\n".to_owned()),
            (2, "fn tail_code() {}\n".to_owned()),
        ],
        "head and tail code-block hits must survive remapping while omitted middle hit is dropped"
    );
}

#[test]
fn transcript_render_cache_tracks_exact_rerender_counts_on_scroll_spinner_and_deltas() {
    let mut app = seed_cached_transcript_app();
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 5);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.handle_key(shift(KeyCode::Up));
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 0);

    app.tick_spinner();
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 0);

    let tool_idx = app
        .entries()
        .iter()
        .position(|e| matches!(e, crate::app::TranscriptEntry::ToolCall { .. }))
        .expect("tool entry");
    app.toggle_entry_expanded(tool_idx);
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 1);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.apply_agent_event(AgentEvent::TextDelta("hello".into()));
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 1);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.apply_agent_event(AgentEvent::TextDelta(" world".into()));
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 1);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.apply_agent_event(AgentEvent::ThinkingDelta("step".into()));
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 1);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t_run".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"cmd": "sleep 1"}),
        summary: Some("sleep 1".into()),
    });
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 1);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.tick_spinner();
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 1);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "t_run".into(),
        name: "bash".into(),
        content: "done".into(),
        is_error: false,
        display: None,
    });
    _ = render_buffer(&app, 80, 16);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.mark_code_block_copied(crate::app::CodeBlockId {
        surface: crate::app::CodeBlockSurface::Transcript,
        entry_idx: 2,
        block_idx: 0,
    });
    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.transcript_render_cache().borrow().render_count(), 1);
}

#[test]
fn transcript_render_cache_invalidates_on_style_changes_and_mutations() {
    let mut app = seed_cached_transcript_app();
    let total_entries = app.entries().len();
    _ = render_buffer(&app, 80, 16);

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    _ = render_buffer(&app, 92, 16);
    assert_eq!(
        app.transcript_render_cache().borrow().render_count(),
        total_entries
    );

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    type_text(&mut app, "/theme");
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Down));
    _ = render_buffer(&app, 92, 16);
    assert_eq!(
        app.transcript_render_cache().borrow().render_count(),
        total_entries
    );

    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    app.handle_key(key(KeyCode::Esc));
    _ = render_buffer(&app, 92, 16);
    assert_eq!(
        app.transcript_render_cache().borrow().render_count(),
        total_entries
    );

    let mut cfg = app.tui_config().clone();
    cfg.chrome.density = Density::Compact;
    app = app.with_tui_config(cfg);
    app.transcript_render_cache()
        .borrow_mut()
        .reset_render_count();
    _ = render_buffer(&app, 92, 16);
    assert_eq!(
        app.transcript_render_cache().borrow().render_count(),
        total_entries
    );

    app.clear_screen(Some(1));
    let cleared = render_to_string(&app, 92, 16);
    assert!(cleared.contains("earlier turn hidden") && !cleared.contains("turn 1"));

    assert!(app.apply_rewind(1, false).is_some());
    assert!(render_to_string(&app, 92, 16).contains("rewound to before turn #2"));

    app.submit_user_message("ephemeral prompt".into(), Vec::new());
    _ = render_buffer(&app, 92, 16);
    app.apply_agent_event(AgentEvent::PromptRejected {
        reason: "policy".into(),
    });
    let rejected = render_to_string(&app, 92, 16);
    assert!(!rejected.contains("ephemeral prompt") && rejected.contains("Blocked by hook: policy"));

    let mut task_app = test_app();
    task_app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-cache",
        "shell",
        "worker",
        Some("running task"),
    ));
    assert!(task_app.open_task_preview(0));
    task_app.apply_plugin_task_event(ox_core::plugin::PluginTaskEvent::Output {
        plugin_name: "tools".into(),
        params: ox_core::plugin::TaskOutputParams {
            task_id: "job-cache".into(),
            stream: ox_core::plugin::TaskOutputStream::Stdout,
            chunk: "initial-warm\n".into(),
            session_id: None,
        },
    });
    _ = render_buffer(&task_app, 90, 16);
    task_app.apply_plugin_task_event(ox_core::plugin::PluginTaskEvent::Output {
        plugin_name: "tools".into(),
        params: ox_core::plugin::TaskOutputParams {
            task_id: "job-cache".into(),
            stream: ox_core::plugin::TaskOutputStream::Stdout,
            chunk: "task-msg-final\n".into(),
            session_id: None,
        },
    });
    let task_view = render_to_string(&task_app, 90, 16);
    assert!(
        task_view.contains("task-msg-final"),
        "task preview cache must stay in sync after output mutation:\n{task_view}"
    );
}

fn seed_cached_transcript_app() -> crate::app::App {
    let mut app = test_app();
    app.set_task_clock_override(Some(std::time::Instant::now()));
    app.submit_user_message("turn 1".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta("plan".into()));
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            ```rs
            fn cached() {}
            ```"
        }
        .into(),
    ));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("turn 1"), Message::assistant("done")],
    });
    app.submit_user_message("turn 2".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "a.rs"}),
        summary: Some("a.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "t1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![
            Message::user("turn 1"),
            Message::assistant("done"),
            Message::user("turn 2"),
            Message::assistant("done 2"),
        ],
    });
    app
}

#[test]
fn subagent_notification_renders_compact_collapsed_expands_opens_viewer_and_preserves_rewind() {
    let completed = SubagentNotification {
        agent_name: "researcher-1".into(),
        description: "Audit auth".into(),
        status: SubagentNotificationStatus::Completed,
        summary: "Found 2 issues".into(),
        detail: (1..=25)
            .map(|i| format!("- finding line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let failed = SubagentNotification {
        agent_name: "worker-2".into(),
        description: "Run checks".into(),
        status: SubagentNotificationStatus::Failed,
        summary: "API error 429: Rate limit exceeded".into(),
        detail: r#"API error 429: {"error":{"message":"Rate limit exceeded"}}"#.into(),
    };

    let mut app = test_app();
    app.submit_user_message("start".into(), Vec::new());
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("[Message from researcher-1]: Background subagent completed")
            .with_display(MessageDisplay::BackgroundNotifications {
                notifications: vec![BackgroundNotification::Subagent(completed.clone())],
            }),
        mode: ox_core::agent::SteeringMode::Queue,
        origin: ox_core::agent::SteeringOrigin::PeerMail,
    });
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    app.submit_prebuilt_user_message(
        Message::user("[Message from worker-2]: Background subagent failed").with_display(
            MessageDisplay::BackgroundNotifications {
                notifications: vec![BackgroundNotification::Subagent(failed.clone())],
            },
        ),
    );
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });

    assert!(matches!(
        &app.entries()[1],
        crate::app::TranscriptEntry::BackgroundNotification { notifications }
            if notifications == std::slice::from_ref(&BackgroundNotification::Subagent(completed.clone()))
    ));
    assert!(app.entries()[1].is_user_turn_entry());
    assert!(app.entries()[2].is_user_turn_entry());

    // Collapsed by default: strictly 1 line per notification, showing agent name, summary, badge.
    let collapsed_output = render_to_string(&app, 100, 14);
    let researcher_lines = collapsed_output
        .lines()
        .filter(|line| line.contains("researcher-1"))
        .count();
    let worker_lines = collapsed_output
        .lines()
        .filter(|line| line.contains("worker-2"))
        .count();
    assert_eq!(researcher_lines, 1);
    assert_eq!(worker_lines, 1);
    assert!(collapsed_output.contains("Found 2 issues"));
    assert!(collapsed_output.contains("completed"));
    assert!(collapsed_output.contains("failed"));
    assert!(!collapsed_output.contains("finding line 1"));

    // Expanding shows bounded inline body and Show all action for long completed detail, and raw
    // JSON for failed detail.
    app.toggle_entry_expanded(1);
    app.toggle_entry_expanded(2);
    let expanded_output = render_to_string(&app, 100, 40);
    assert!(expanded_output.contains("finding line 1"));
    assert!(expanded_output.contains("Show all"));
    assert!(expanded_output.contains(r#"{"error":{"message":"Rate limit exceeded"}}"#));

    // EntryViewer opens, renders, and copies exact detail for completed and failed notifications.
    assert!(app.open_entry_viewer(crate::app::EntryViewerSource::Transcript, 1));
    let viewer_output = render_to_string(&app, 100, 30);
    assert!(viewer_output.contains("researcher-1 (completed)"));
    assert!(viewer_output.contains("finding line 1"));
    let copied = match app.fullscreen() {
        Some(crate::app::FullscreenMode::EntryViewer(state)) => state.copy_text(),
        _ => None,
    };
    assert_eq!(copied.as_deref(), Some(completed.detail.as_str()));
    app.close_entry_viewer();

    assert!(app.open_entry_viewer(crate::app::EntryViewerSource::Transcript, 2));
    let failed_copied = match app.fullscreen() {
        Some(crate::app::FullscreenMode::EntryViewer(state)) => state.copy_text(),
        _ => None,
    };
    assert_eq!(failed_copied.as_deref(), Some(failed.detail.as_str()));
    app.close_entry_viewer();
}

#[test]
fn batched_subagent_notifications_render_expand_and_copy_with_headers() {
    let completed = SubagentNotification {
        agent_name: "researcher-1".into(),
        description: "Audit auth".into(),
        status: SubagentNotificationStatus::Completed,
        summary: "Found 2 issues".into(),
        detail: "Found 2 issues".into(),
    };
    let failed = SubagentNotification {
        agent_name: "worker-2".into(),
        description: "Run checks".into(),
        status: SubagentNotificationStatus::Failed,
        summary: "API error 429: Rate limit exceeded".into(),
        detail: r#"API error 429: {"error":{"message":"Rate limit exceeded"}}"#.into(),
    };
    let blank_detail = SubagentNotification {
        agent_name: "quiet-3".into(),
        description: "Ping".into(),
        status: SubagentNotificationStatus::Completed,
        summary: "Summary fallback".into(),
        detail: "   ".into(),
    };
    let batched_msg =
        Message::user("batched").with_display(MessageDisplay::BackgroundNotifications {
            notifications: vec![
                BackgroundNotification::Subagent(completed.clone()),
                BackgroundNotification::Subagent(failed.clone()),
                BackgroundNotification::Subagent(blank_detail),
            ],
        });
    let mut batched_app = test_app().with_messages(vec![batched_msg]);
    let batched_collapsed = render_to_string(&batched_app, 100, 12);
    assert!(batched_collapsed.contains("Subagents"));
    assert!(batched_collapsed.contains("1 failed, 2 completed"));
    batched_app.toggle_entry_expanded(0);
    let batched_expanded = render_to_string(&batched_app, 100, 30);
    assert!(batched_expanded.contains("researcher-1 (completed)"));
    assert!(batched_expanded.contains("worker-2 (failed)"));
    assert!(batched_app.open_entry_viewer(crate::app::EntryViewerSource::Transcript, 0));
    let batched_copied = match batched_app.fullscreen() {
        Some(crate::app::FullscreenMode::EntryViewer(state)) => state.copy_text(),
        _ => None,
    };
    let completed_detail = &completed.detail;
    let failed_detail = &failed.detail;
    assert_eq!(
        batched_copied.as_deref(),
        Some(
            formatdoc! {"
                [researcher-1]
                {completed_detail}

                [worker-2]
                {failed_detail}

                [quiet-3]
                Summary fallback"
            }
            .as_str()
        )
    );
    batched_app.close_entry_viewer();
}

#[test]
fn subagent_notification_preserves_rewind_alignment_and_prompt_rejected_discard() {
    let completed = SubagentNotification {
        agent_name: "researcher-1".into(),
        description: "Audit auth".into(),
        status: SubagentNotificationStatus::Completed,
        summary: "Found 2 issues".into(),
        detail: "Found 2 issues".into(),
    };
    let failed = SubagentNotification {
        agent_name: "worker-2".into(),
        description: "Run checks".into(),
        status: SubagentNotificationStatus::Failed,
        summary: "API error 429: Rate limit exceeded".into(),
        detail: r#"API error 429: {"error":{"message":"Rate limit exceeded"}}"#.into(),
    };

    // PromptRejected drops a pending BackgroundNotification turn before any earlier User turn.
    let mut rejected_app = test_app();
    rejected_app.submit_user_message("keep me".into(), Vec::new());
    rejected_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: rejected_app.messages().to_vec(),
    });
    rejected_app.submit_prebuilt_user_message(
        Message::user("[Message from worker-2]: failed").with_display(
            MessageDisplay::BackgroundNotifications {
                notifications: vec![BackgroundNotification::Subagent(failed.clone())],
            },
        ),
    );
    rejected_app.apply_agent_event(AgentEvent::PromptRejected {
        reason: "policy".into(),
    });
    assert_eq!(rejected_app.messages().len(), 1);
    assert_eq!(
        rejected_app.entries(),
        &[
            crate::app::TranscriptEntry::User("keep me".into()),
            crate::app::TranscriptEntry::System("Blocked by hook: policy".into()),
        ]
    );

    // Rewind before a subsequent User turn preserves 1-to-1 turn alignment across notifications.
    let mut app = test_app();
    app.submit_user_message("start".into(), Vec::new());
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("[Message from researcher-1]: done").with_display(
            MessageDisplay::BackgroundNotifications {
                notifications: vec![BackgroundNotification::Subagent(completed.clone())],
            },
        ),
        mode: ox_core::agent::SteeringMode::Queue,
        origin: ox_core::agent::SteeringOrigin::PeerMail,
    });
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    app.submit_prebuilt_user_message(
        Message::user("[Message from worker-2]: failed").with_display(
            MessageDisplay::BackgroundNotifications {
                notifications: vec![BackgroundNotification::Subagent(failed.clone())],
            },
        ),
    );
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    app.submit_user_message("after notifications".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    assert_eq!(
        app.apply_rewind(3, false).as_deref(),
        Some("after notifications")
    );
    assert_eq!(app.messages().len(), 3);
    assert_eq!(
        app.entries(),
        &[
            crate::app::TranscriptEntry::User("start".into()),
            crate::app::TranscriptEntry::BackgroundNotification {
                notifications: vec![BackgroundNotification::Subagent(completed)],
            },
            crate::app::TranscriptEntry::BackgroundNotification {
                notifications: vec![BackgroundNotification::Subagent(failed)],
            },
            crate::app::TranscriptEntry::System("rewound to before turn #4".into()),
        ]
    );
}

#[test]
fn background_task_and_mixed_notifications_render_collapsed_expanded_and_viewer() {
    let task_ok = BackgroundTaskNotification {
        task_id: "bg-1".into(),
        kind: "bash".into(),
        label: "cargo test".into(),
        status: TaskFinalState::Completed,
        exit_code: Some(0),
        duration_ms: Some(2_400),
        detail: "42 tests passed".into(),
        output_path: Some("/tmp/bg-1.log".into()),
    };
    let task_err = BackgroundTaskNotification {
        task_id: "bg-2".into(),
        kind: "bash".into(),
        label: "cargo clippy".into(),
        status: TaskFinalState::Failed,
        exit_code: Some(101),
        duration_ms: None,
        detail: "warning treated as error\nunused variable `x`".into(),
        output_path: None,
    };
    let subagent = SubagentNotification {
        agent_name: "reviewer-1".into(),
        description: "Audit".into(),
        status: SubagentNotificationStatus::Completed,
        summary: "No issues found".into(),
        detail: "All good.".into(),
    };

    let mut app = test_app();
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("task done").with_display(MessageDisplay::BackgroundNotifications {
            notifications: vec![BackgroundNotification::Task(task_ok)],
        }),
        mode: ox_core::agent::SteeringMode::Queue,
        origin: ox_core::agent::SteeringOrigin::PeerMail,
    });
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("mixed done").with_display(
            MessageDisplay::BackgroundNotifications {
                notifications: vec![
                    BackgroundNotification::Subagent(subagent),
                    BackgroundNotification::Task(task_err),
                ],
            },
        ),
        mode: ox_core::agent::SteeringMode::Queue,
        origin: ox_core::agent::SteeringOrigin::PeerMail,
    });
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });

    let collapsed = render_to_string(&app, 100, 14);
    assert!(
        collapsed.contains("bash cargo test")
            && collapsed.contains("completed")
            && collapsed.contains("2.4s"),
        "single task notification should show kind, label, badge, and duration:\n{collapsed}"
    );
    assert!(
        collapsed.contains("Background reviewer-1, cargo clippy")
            && collapsed.contains("1 failed, 1 completed"),
        "mixed batch should show `Background` header and aggregate counts:\n{collapsed}"
    );

    app.set_expanded(true);
    let expanded = render_to_string(&app, 100, 20);
    assert!(
        expanded.contains("42 tests passed") && expanded.contains("Output log: /tmp/bg-1.log"),
        "expanded task notification should show detail and output log path:\n{expanded}"
    );
    assert!(
        expanded.contains("cargo clippy (exit 101)") && expanded.contains("unused variable `x`"),
        "expanded mixed batch should render subheaders and error lines:\n{expanded}"
    );

    assert!(app.open_entry_viewer(crate::app::EntryViewerSource::Transcript, 0));
    let viewer = render_to_string(&app, 100, 16);
    assert!(
        viewer.contains("cargo test (completed)")
            && viewer.contains("42 tests passed")
            && viewer.contains("Output log: /tmp/bg-1.log"),
        "entry viewer should show task title, body, and output log:\n{viewer}"
    );
    let copied = match app.fullscreen() {
        Some(crate::app::FullscreenMode::EntryViewer(state)) => state.copy_text(),
        _ => None,
    };
    assert_eq!(
        copied.as_deref(),
        Some("42 tests passed\nOutput log: /tmp/bg-1.log")
    );
}

#[test]
fn focus_view_collapses_completed_tools_expands_single_group_and_keeps_running_and_errors_visible()
{
    let cfg = TuiConfig {
        transcript_view: TranscriptViewMode::Focus,
        ..TuiConfig::default()
    };
    let mut app = test_app().with_tui_config(cfg);
    assert_eq!(app.transcript_view(), TranscriptViewMode::Focus);

    app.submit_user_message("inspect repo".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta("planning".into()));
    for (id, name) in [
        ("t1", "read"),
        ("t2", "read"),
        ("t3", "grep"),
        ("t4", "bash"),
        ("t5", "mcp__docs__search"),
        ("t6", "glob"),
    ] {
        push_focus_tool_result(&mut app, id, name, "ok", false);
    }
    push_focus_tool_result(&mut app, "t-err", "bash", "command failed", true);
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t-run".into(),
        name: "edit".into(),
        arguments: "{}".into(),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::TextDelta("Final answer".into()));

    let collapsed = render_to_string(&app, 100, 24);
    assert!(
        collapsed.contains("▸ ✓ 6 tool calls (read ×2, MCP, bash, glob, +1 more) · 1 thinking"),
        "expected collapsed Focus summary row:\n{collapsed}"
    );
    assert!(
        collapsed.contains("command failed") && collapsed.contains("edit"),
        "failed and running tools must stay visible in Focus mode:\n{collapsed}"
    );
    let collapsed_rows: Vec<&str> = collapsed.lines().map(str::trim_end).collect();
    let row_of = |needle: &str| {
        collapsed_rows
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("row `{needle}` missing:\n{collapsed}"))
    };
    let user_row = row_of("inspect repo");
    let summary_row = row_of("▸ ✓ 6 tool calls");
    let answer_row = row_of("Final answer");
    assert_eq!(summary_row - user_row, 2, "collapsed:\n{collapsed}");
    assert!(
        row_of("command failed") > summary_row
            && row_of("edit") > row_of("command failed")
            && answer_row > row_of("edit")
            && !collapsed_rows[user_row..=answer_row]
                .windows(2)
                .any(|pair| pair[0].is_empty() && pair[1].is_empty()),
        "collapsed members must not leave consecutive blank lines:\n{collapsed}"
    );

    let row = u16::try_from(summary_row).expect("row fits u16");
    click_at(&mut app, 2, row);

    let expanded_group = render_to_string(&app, 100, 30);
    assert!(
        expanded_group.contains("▾ ✓ 6 tool calls")
            && expanded_group.contains("read")
            && expanded_group.contains("grep"),
        "expanded group should show collapse chevron and individual entries:\n{expanded_group}"
    );

    let expanded_header_row = expanded_group
        .lines()
        .position(|line| line.contains("▾ ✓ 6 tool calls"))
        .expect("expanded header row present");
    click_at(
        &mut app,
        2,
        u16::try_from(expanded_header_row).expect("row fits u16"),
    );
    let collapsed_again = render_to_string(&app, 100, 24);
    assert!(
        collapsed_again.contains("▸ ✓ 6 tool calls"),
        "clicking expanded summary header must collapse group again:\n{collapsed_again}"
    );

    _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT));
    assert_eq!(app.transcript_view(), TranscriptViewMode::Normal);
    _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert_eq!(app.transcript_view(), TranscriptViewMode::Expanded);
    _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT));
    assert_eq!(app.transcript_view(), TranscriptViewMode::Focus);

    app.interrupt_active_turn();
    _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(
        app.fullscreen(),
        Some(crate::app::FullscreenMode::Rewind(_))
    ));
    _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::ALT));
    assert_eq!(app.transcript_view(), TranscriptViewMode::Focus);
}

#[test]
fn focus_view_formats_thinking_only_ascii_and_nonzero_duration() {
    let preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let mut cfg =
        resolve_tui_config(None, Some(&preset), &toml::Table::new()).expect("resolve ascii preset");
    cfg.transcript_view = TranscriptViewMode::Focus;
    let tool_ok = cfg.glyphs.tool_ok.clone();
    let mut app = test_app().with_tui_config(cfg);

    app.submit_user_message("think first".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta("step one".into()));
    let thinking_only = render_to_string(&app, 100, 16);
    assert!(
        thinking_only.contains("> 1 thinking block"),
        "expected ASCII thinking-only focus summary:\n{thinking_only}"
    );

    app.apply_agent_event(AgentEvent::TextDelta("middle".into()));
    let started = app.task_clock_now();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t-dur".into(),
        name: "read".into(),
        arguments: "{}".into(),
        summary: None,
    });
    app.set_task_clock_override(Some(started + Duration::from_millis(1_500)));
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "t-dur".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    let with_duration = render_to_string(&app, 100, 18);
    let expected = format!("> {tool_ok} 1 tool call (read) | 1.5s");
    assert!(
        with_duration.contains(&expected),
        "expected ASCII separator and aggregated duration `{expected}` in focus summary:\n{with_duration}"
    );
}

#[test]
fn focus_view_sanitizes_tool_names_before_categorizing_and_formatting() {
    let cfg = TuiConfig {
        transcript_view: TranscriptViewMode::Focus,
        ..TuiConfig::default()
    };
    let mut app = test_app().with_tui_config(cfg);

    app.submit_user_message("run tools".into(), Vec::new());
    push_focus_tool_result(
        &mut app,
        "t1",
        concat!("\x1b[31m", "bash", "\x1b[0m"),
        "ok",
        false,
    );
    push_focus_tool_result(&mut app, "t2", "bash", "ok", false);
    push_focus_tool_result(
        &mut app,
        "t3",
        "\x1b]52;c;ZGF0YQ==\x07mcp__docs__search",
        "ok",
        false,
    );

    let rendered = render_to_string(&app, 100, 16);
    assert!(
        rendered.contains("▸ ✓ 3 tool calls (bash ×2, MCP)"),
        "expected sanitized and coalesced Focus summary:\n{rendered}"
    );
    assert!(
        !rendered.chars().any(|ch| ch.is_control() && ch != '\n'),
        "Focus summary must not contain escape or control characters:\n{rendered:?}"
    );
}

#[test]
fn non_expandable_tool_calls_omit_toggle_hits_and_running_calls_toggle_across_view_modes() {
    let mut app = test_app();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "empty-run".into(),
        name: "noop_run".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "empty-ok".into(),
        name: "noop_ok".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "empty-ok".into(),
        name: "noop_ok".into(),
        content: String::new(),
        is_error: false,
        display: None,
    });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "subagent-run".into(),
        name: "invoke_subagent".into(),
        arguments: serde_json::json!({
            "profile": "explorer",
            "prompt": "inspect workspace crates"
        }),
        summary: None,
    });
    app.set_turn_started_at(None);

    let screen = render_to_string(&app, 100, 24);
    assert!(
        screen.contains("  ⣾ noop_run"),
        "empty running tool call must render blank marker:\n{screen}"
    );
    assert!(
        screen.contains("  ✓ noop_ok"),
        "empty ok tool call must render blank marker:\n{screen}"
    );
    assert!(
        screen.contains("▸ ⣾ invoke_subagent"),
        "running tool call with structured args must render collapsed chevron:\n{screen}"
    );

    let row_of = |text: &str, needle: &str| {
        let row = text
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("expected `{needle}` in:\n{text}"));
        u16::try_from(row).expect("row fits in u16")
    };
    let empty_run_row = row_of(&screen, "noop_run");
    let empty_ok_row = row_of(&screen, "noop_ok");
    let subagent_row = row_of(&screen, "invoke_subagent");

    assert_ne!(
        app.hit_map().borrow().hit_test(2, empty_run_row),
        Some(HitTarget::TranscriptToggleEntry(0)),
        "empty running tool call must not register toggle hit target"
    );
    assert_ne!(
        app.hit_map().borrow().hit_test(2, empty_ok_row),
        Some(HitTarget::TranscriptToggleEntry(1)),
        "empty ok tool call must not register toggle hit target"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(2, subagent_row),
        Some(HitTarget::TranscriptToggleEntry(2)),
        "running tool call with args must register toggle hit target"
    );

    click_at(&mut app, 2, subagent_row);
    let expanded_in_normal = render_to_string(&app, 100, 24);
    assert!(
        expanded_in_normal.contains("▾ ⣾ invoke_subagent")
            && expanded_in_normal.contains("prompt : inspect workspace crates"),
        "clicking running tool call in Normal mode must reveal structured args:\n{expanded_in_normal}"
    );

    app.set_transcript_view(TranscriptViewMode::Focus);
    let in_focus = render_to_string(&app, 100, 24);
    assert!(
        in_focus.contains("▸ ⣾ invoke_subagent"),
        "running tool call remains visible and expandable in Focus mode:\n{in_focus}"
    );
    let focus_row = row_of(&in_focus, "invoke_subagent");
    click_at(&mut app, 2, focus_row);
    let expanded_in_focus = render_to_string(&app, 100, 24);
    assert!(
        expanded_in_focus.contains("▾ ⣾ invoke_subagent")
            && expanded_in_focus.contains("prompt : inspect workspace crates"),
        "clicking running tool call in Focus mode must reveal structured args:\n{expanded_in_focus}"
    );

    app.set_transcript_view(TranscriptViewMode::Expanded);
    let in_expanded = render_to_string(&app, 100, 24);
    assert!(
        in_expanded.contains("▾ ⣾ invoke_subagent")
            && in_expanded.contains("prompt : inspect workspace crates"),
        "running tool call expands structured args in Expanded mode:\n{in_expanded}"
    );
}

#[test]
fn user_attachment_chips_render_with_preset_glyphs_indexing_styling_and_wrapping() {
    let img = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("shot.png".into()),
        source: AttachmentSource::Base64 {
            data: "AAAA".into(),
        },
    };
    let custom = ContentBlock::Attachment {
        media_type: "application/x-custom".into(),
        filename: Some(concat!("\x1b[31m", "notes\n1.bin\x1b[0m").into()),
        source: AttachmentSource::Base64 {
            data: "BBBB".into(),
        },
    };

    for (preset, single_expected, multi_expected) in [
        (
            "default",
            "[◫ Image #1: shot.png]",
            "[◫ Image #2: shot.png] [◫ File #3: notes 1.bin]",
        ),
        (
            "nerd",
            "[\u{f03e} Image #1: shot.png]",
            "[\u{f03e} Image #2: shot.png] [\u{f0c6} File #3: notes 1.bin]",
        ),
        (
            "ascii",
            "[Image #1: shot.png]",
            "[Image #2: shot.png] [File #3: notes 1.bin]",
        ),
    ] {
        let preset_table = load_builtin_tui_preset(preset).expect("load preset");
        let cfg =
            resolve_tui_config(None, Some(&preset_table), &toml::Table::new()).expect("resolve");
        let mut app = test_app().with_tui_config(cfg);
        app.submit_user_blocks(vec![
            ContentBlock::Text {
                text: "See ".into(),
                citations: Vec::new(),
            },
            img.clone(),
        ]);
        app.submit_user_blocks(vec![img.clone(), custom.clone()]);

        let buf = render_buffer(&app, 80, 14);
        let screen = buffer_text(&buf);
        assert!(
            screen.contains(&format!("See {single_expected}")),
            "preset={preset}: single attachment chip mismatch:\n{screen}"
        );
        assert!(
            screen.contains(multi_expected),
            "preset={preset}: multi-attachment chip mismatch:\n{screen}"
        );
        assert!(
            !screen.contains("[31m"),
            "preset={preset}: ANSI escape leaked into filename:\n{screen}"
        );

        let expected_chip_style = app.theme().attachment_chip_style();
        let expected_body_style = app.theme().message.user_body;
        let single_row = (0..buf.area.height)
            .find(|&y| row_text(&buf, y).contains(single_expected))
            .expect("single chip row");
        let chip_col = (0..buf.area.width)
            .find(|&x| buf[(x, single_row)].symbol() == "[")
            .expect("chip opening bracket");
        let body_col = (0..buf.area.width)
            .find(|&x| buf[(x, single_row)].symbol() == "S")
            .expect("body text start");
        assert_cell_style(
            &buf[(chip_col, single_row)],
            expected_chip_style,
            preset,
            "chip cell",
        );
        assert_cell_style(
            &buf[(body_col, single_row)],
            expected_body_style,
            preset,
            "body cell",
        );
    }
}

#[test]
fn user_attachment_chips_preserve_style_when_wrapped_narrow() {
    let img = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("shot.png".into()),
        source: AttachmentSource::Base64 {
            data: "AAAA".into(),
        },
    };
    let custom = ContentBlock::Attachment {
        media_type: "application/x-custom".into(),
        filename: Some(concat!("\x1b[31m", "notes\n1.bin\x1b[0m").into()),
        source: AttachmentSource::Base64 {
            data: "BBBB".into(),
        },
    };

    let mut narrow_app = test_app();
    narrow_app.submit_user_blocks(vec![
        ContentBlock::Text {
            text: "Inspect ".into(),
            citations: Vec::new(),
        },
        img,
        custom,
    ]);
    let narrow_buf = render_buffer(&narrow_app, 18, 16);
    let narrow_screen = buffer_text(&narrow_buf);
    assert!(
        narrow_screen.contains("[◫ Image")
            && narrow_screen.contains("#1: shot.png]")
            && narrow_screen.contains("File #2: notes")
            && narrow_screen.contains("1.bin]"),
        "narrow wrapping must preserve both attachment chips:\n{narrow_screen}"
    );
    let wrapped_chip_row = (0..narrow_buf.area.height)
        .find(|&y| row_text(&narrow_buf, y).contains("#1: shot.png]"))
        .expect("wrapped chip continuation row");
    let wrapped_chip_col = (0..narrow_buf.area.width)
        .find(|&x| narrow_buf[(x, wrapped_chip_row)].symbol() == "#")
        .expect("wrapped chip # cell");
    assert_cell_style(
        &narrow_buf[(wrapped_chip_col, wrapped_chip_row)],
        narrow_app.theme().attachment_chip_style(),
        "narrow",
        "wrapped chip continuation",
    );
}

#[test]
fn focus_expanded_group_indents_wraps_and_shifts_child_hits() {
    let cfg = TuiConfig {
        transcript_view: TranscriptViewMode::Focus,
        ..TuiConfig::default()
    };
    let mut app = test_app().with_tui_config(cfg);
    app.submit_user_message("audit".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Investigating a long reasoning line that must wrap cleanly inside the indented width END_THINK".into(),
    ));
    push_focus_tool_result(&mut app, "t1", "read", "line one\nTOOL_BODY_MARKER", false);
    app.apply_agent_event(AgentEvent::TextDelta("Done".into()));

    let collapsed = render_to_string(&app, 44, 22);
    let summary_row = collapsed
        .lines()
        .position(|line| line.contains("▸ ✓ 1 tool call"))
        .expect("collapsed focus summary row");
    click_at(
        &mut app,
        0,
        u16::try_from(summary_row).expect("row fits u16"),
    );

    let expanded = render_to_string(&app, 44, 22);
    let rows: Vec<&str> = expanded.lines().map(str::trim_end).collect();
    let header_row = rows
        .iter()
        .position(|line| line.contains("▾ ✓ 1 tool call"))
        .expect("expanded header row");
    let first_child_row = header_row + 1;
    assert!(
        rows[first_child_row].starts_with("├─ "),
        "first expanded child must start with branch guide:\n{expanded}"
    );
    let wrapped_thinking_row = rows
        .iter()
        .position(|line| line.contains("END_THINK"))
        .expect("wrapped thinking tail row");
    assert!(
        wrapped_thinking_row > first_child_row && rows[wrapped_thinking_row].starts_with("│  "),
        "wrapped thinking continuation must stay within inner width with continuation guide:\n{expanded}"
    );
    let tool_row = rows
        .iter()
        .position(|line| line.starts_with("└─ ") && line.contains("read"))
        .expect("last expanded child tool row");
    assert!(
        !expanded.contains("TOOL_BODY_MARKER"),
        "tool call should start collapsed:\n{expanded}"
    );

    // Clicking the tree gutter must not toggle the child tool call.
    click_at(&mut app, 0, u16::try_from(tool_row).expect("row fits u16"));
    let after_gutter_click = render_to_string(&app, 44, 22);
    assert!(
        !after_gutter_click.contains("TOOL_BODY_MARKER"),
        "gutter click must not toggle child entry:\n{after_gutter_click}"
    );

    // Clicking inside the shifted child body toggles the tool call open.
    click_at(&mut app, 4, u16::try_from(tool_row).expect("row fits u16"));
    let after_body_click = render_to_string(&app, 44, 22);
    assert!(
        after_body_click.contains("TOOL_BODY_MARKER"),
        "shifted child body click must toggle tool entry:\n{after_body_click}"
    );
}

fn push_focus_tool_result(app: &mut App, id: &str, name: &str, content: &str, is_error: bool) {
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: id.into(),
        name: name.into(),
        arguments: "{}".into(),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: id.into(),
        name: name.into(),
        content: content.into(),
        is_error,
        display: None,
    });
}

fn click_at(app: &mut App, column: u16, row: u16) {
    _ = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
    _ = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    });
}
