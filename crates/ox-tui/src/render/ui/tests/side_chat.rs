use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::Message;

use super::{render_buffer, render_frame, render_to_string, row_text, test_app};
use crate::input::keymap::CommandId;
use crate::input::overlay::Overlay;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::hit_map::HitTarget;
use crate::style::config::{LayoutSlot, TuiConfig};

#[test]
fn wide_terminal_renders_horizontal_split_with_focus_border_and_cursor() {
    let mut app = test_app().with_messages(vec![
        Message::user("main hello"),
        Message::assistant("main reply"),
    ]);
    app.open_side_chat(
        Some("child-1".into()),
        "Cache audit".into(),
        app.messages().to_vec(),
        2,
    );
    app.apply_side_chat_event(AgentEvent::TextDelta("side answer".into()));

    let (buf, cursor) = render_frame(&app, 130, 24);
    let rendered = crate::test_support::buffer_text(&buf);
    assert!(rendered.contains("main hello"));
    assert!(rendered.contains("Side: Cache audit"));
    assert!(rendered.contains("Alt+S switch · Esc main"));
    assert!(rendered.contains("Forked from main (2 messages)"));
    assert!(rendered.contains("side answer"));

    let split_x = (0..130)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("side pane top-left border");
    assert!(
        (81..=85).contains(&split_x),
        "expected default 36% right dock around column 83, got {split_x}"
    );

    let cursor_x = cursor.x;
    assert!(
        cursor_x >= split_x,
        "focused side chat cursor ({cursor_x}) must be inside right pane (>= {split_x})"
    );

    assert_eq!(
        buf[(split_x, 0)].style().fg,
        app.theme().chrome.border_focused.fg,
        "focused side chat pane must use focused border style"
    );

    app.unfocus_side_chat();
    let (unfocused_buf, unfocused_cursor) = render_frame(&app, 130, 24);
    let unfocused_x = unfocused_cursor.x;
    assert!(
        unfocused_x < split_x,
        "unfocused side chat must return cursor to main pane (< {split_x}), got {unfocused_x}"
    );

    assert_eq!(
        unfocused_buf[(split_x, 0)].style().fg,
        app.theme().chrome.border.fg,
        "unfocused side chat pane must stay visible with unfocused border style"
    );
}

#[test]
fn wide_terminal_drops_side_chat_focus_border_and_title_while_overlay_is_open() {
    let mut app = test_app().with_messages(vec![Message::user("main hello")]);
    app.open_side_chat(None, "Overlay focus".into(), app.messages().to_vec(), 1);
    let theme = app.theme().clone();

    let focused_buf = render_buffer(&app, 120, 24);
    let split_x = (0..120)
        .find(|&x| focused_buf[(x, 0)].symbol() == "╭")
        .expect("side pane top-left border");
    let title_x = (split_x..120)
        .find(|&x| focused_buf[(x, 1)].symbol() == "S" && focused_buf[(x + 1, 1)].symbol() == "i")
        .expect("side pane title cell");

    assert_eq!(
        focused_buf[(split_x, 0)].style().fg,
        theme.chrome.border_focused.fg,
        "focused side chat border must use focused style when no overlay is open"
    );

    assert_eq!(
        focused_buf[(title_x, 1)].style().fg,
        theme.overlay.title.fg,
        "focused side chat title must use title style when no overlay is open"
    );

    assert_eq!(
        focused_buf[(title_x, 1)].style().add_modifier,
        theme.overlay.title.add_modifier,
        "focused side chat title modifiers must match overlay.title when no overlay is open"
    );

    app.open_overlay(Overlay::confirm(
        "Permission Required",
        "Allow tool `bash` to run?",
    ));
    assert_eq!(app.focus_target(), crate::app::FocusTarget::Overlay);
    assert!(!app.is_side_chat_focused());
    let overlay_buf = render_buffer(&app, 120, 24);

    assert_eq!(
        overlay_buf[(split_x, 0)].style().fg,
        theme.chrome.border.fg,
        "side chat border must drop focused style while an overlay is open"
    );

    assert_eq!(
        overlay_buf[(title_x, 1)].style().fg,
        theme.chrome.muted.fg,
        "side chat title must drop focused style while an overlay is open"
    );

    assert_eq!(
        overlay_buf[(title_x, 1)].style().add_modifier,
        theme.chrome.muted.add_modifier,
        "side chat title modifiers must match chrome.muted while an overlay is open"
    );
}

#[test]
fn narrow_terminal_shows_vertical_drawer_when_focused_and_header_badge_when_unfocused() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_messages(vec![Message::user("main msg")]);
    app.open_side_chat(None, "Quick check".into(), app.messages().to_vec(), 1);

    let tall = render_to_string(&app, 80, 24);
    assert!(tall.contains("main msg"));
    assert!(tall.contains("Side: Quick check"));
    assert!(tall.contains("Alt+S switch · Esc hide"));
    assert!(tall.contains("Forked from main (1 message)"));

    let short = render_to_string(&app, 80, 14);
    assert!(short.contains("Side: Quick check"));
    assert!(
        !short.contains("main msg"),
        "short narrow terminal should give full body above statusline to side pane"
    );

    app.unfocus_side_chat();
    let unfocused_tall = render_buffer(&app, 80, 24);
    let header = row_text(&unfocused_tall, 0);
    assert!(
        header.contains("• Side"),
        "unfocused narrow header must show side badge, got: {header:?}"
    );

    let full_text = crate::test_support::buffer_text(&unfocused_tall);
    assert!(
        full_text.contains("Side: Quick check"),
        "tall narrow terminal responsively demotes side chat to bottom dock"
    );

    let unfocused_short = render_to_string(&app, 80, 14);
    assert!(
        !unfocused_short.contains("Side: Quick check"),
        "short unfocused narrow terminal must hide the side drawer"
    );
}

#[test]
fn narrow_short_side_chat_renders_notice_bar() {
    let mut app = test_app().with_messages(vec![Message::user("main msg")]);
    app.open_side_chat(None, "Quick check".into(), app.messages().to_vec(), 1);
    app.upsert_notice(
        Notice::new(
            "tui.mouse_capture",
            NoticeSeverity::Info,
            "Mouse capture: on (session only)",
        )
        .queued(),
    );

    let rendered = render_to_string(&app, 60, 14);
    assert!(
        rendered.contains("Side: Quick check"),
        "narrow short side chat should render header:\n{rendered}"
    );
    assert!(
        rendered.contains("Mouse capture: on (session only)"),
        "narrow short focused side chat must render primary notice in NoticeBar:\n{rendered}"
    );
}

#[test]
fn narrow_terminal_keeps_inline_overlay_visible_when_side_chat_is_focused() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_messages(vec![Message::user("main task")]);
    app.open_side_chat(None, "Side check".into(), app.messages().to_vec(), 1);
    app.open_overlay(Overlay::confirm(
        "Permission Required",
        "Allow tool `bash` to run?",
    ));

    let buf = render_buffer(&app, 80, 18);
    let full_text = crate::test_support::buffer_text(&buf);
    assert!(
        full_text.contains("Permission Required"),
        "inline overlay must remain visible on narrow terminals even when side chat is focused"
    );

    let header = row_text(&buf, 0);
    assert!(
        header.contains("• Side"),
        "narrow header must keep the side badge while an overlay preempts the drawer, got: {header:?}"
    );
}

#[test]
fn side_chat_renders_streaming_spinner_multiline_composer_and_compact_heights() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_messages(vec![Message::user("main")]);
    app.open_side_chat(None, "Stream".into(), app.messages().to_vec(), 1);
    app.handle_paste("line one\nline two".into());

    let multiline = render_to_string(&app, 110, 24);
    assert!(multiline.contains("line one"));
    assert!(multiline.contains("line two"));

    _ = app.handle_key(crate::test_support::key(crossterm::event::KeyCode::Enter));
    assert!(app.needs_spinner());

    let streaming_wide = render_to_string(&app, 110, 24);
    assert!(streaming_wide.contains("Thinking..."));
    assert!(streaming_wide.contains("Working..."));

    let compact_mid = render_to_string(&app, 60, 6);
    assert!(compact_mid.contains("Side: Stream"));

    let compact_tiny = render_to_string(&app, 60, 4);
    assert!(compact_tiny.contains("Side: Stream"));

    app.unfocus_side_chat();
    let unfocused = render_buffer(&app, 80, 24);
    let header = row_text(&unfocused, 0);
    assert!(
        header.contains("Side"),
        "streaming narrow header must show side badge with spinner, got: {header:?}"
    );
}

#[test]
fn side_chat_header_shows_bound_shortcuts_for_the_current_focus() {
    let mut app = test_app().with_messages(vec![Message::user("main hello")]);
    app.open_side_chat(None, "Side chat".into(), app.messages().to_vec(), 1);

    let wide_idle = render_to_string(&app, 150, 24);
    assert!(
        wide_idle.contains("Alt+S switch · Esc main · Ctrl+C hide"),
        "wide side chat header must advertise hide shortcut:\n{wide_idle}"
    );

    app.unfocus_side_chat();
    let unfocused = render_to_string(&app, 150, 24);
    assert!(!unfocused.contains("Ctrl+C hide"));
    assert!(!unfocused.contains("Esc main"));
    assert!(app.focus_side_chat());
    app.keymap_mut().unbind_command(CommandId::Interrupt);
    let unbound = render_to_string(&app, 150, 24);
    assert!(unbound.contains("Alt+S switch · Esc main"));
    assert!(!unbound.contains("Ctrl+C hide"));

    app.keymap_mut().unbind_command(CommandId::ToggleSideChat);
    app.keymap_mut().bind(
        "ctrl+x ctrl+s"
            .parse::<crate::input::keymap::KeySequence>()
            .expect("valid chord sequence"),
        CommandId::ToggleSideChat,
    );
    let chord_header = render_to_string(&app, 150, 24);
    assert!(
        chord_header.contains("Ctrl+X Ctrl+S switch · Esc main"),
        "side chat header must render multi-chord bindings via compact_label:\n{chord_header}"
    );
}

#[test]
fn side_chat_shows_elapsed_activity_or_header_spinner_until_done() {
    let mut app = test_app();
    app.open_side_chat(None, "Side chat".into(), Vec::new(), 0);
    let start = Instant::now();
    app.set_task_clock_override(Some(start));
    app.handle_paste("check cache".into());
    assert!(!render_to_string(&app, 150, 24).contains("Ctrl+C hide"));
    _ = app.handle_key(crate::test_support::key(crossterm::event::KeyCode::Enter));

    app.set_task_clock_override(Some(start + Duration::from_secs(5)));
    let frame = app.tui_config().glyphs.spinner_frame(app.spinner_tick());
    let spinner = format!("{frame} Side chat");
    let wide_busy = render_to_string(&app, 150, 24);
    assert!(!wide_busy.contains(&spinner));
    assert!(!wide_busy.contains("Ctrl+C hide"));
    assert!(
        wide_busy.contains("Thinking... (5s)"),
        "busy side chat must show activity row with elapsed time:\n{wide_busy}"
    );
    assert!(
        wide_busy.contains("Working..."),
        "busy side chat composer placeholder must match main session:\n{wide_busy}"
    );

    let short = render_to_string(&app, 150, 7);
    assert!(short.contains(&spinner), "{short}");
    assert!(!short.contains("Thinking..."));

    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "lib.rs"}),
        summary: Some("lib.rs".into()),
    });
    let wide_tool = render_to_string(&app, 150, 24);
    assert!(
        wide_tool.contains("Running read... (5s)"),
        "busy side chat running a tool must show tool activity label:\n{wide_tool}"
    );

    app.set_task_clock_override(Some(start + Duration::from_secs(7)));
    assert!(render_to_string(&app, 150, 24).contains("Running read... (turn 7s)"));

    let mut config = app.tui_config().clone();
    config.chrome.activity_indicator = false;
    app = app.with_tui_config(config.clone());
    let compact = render_to_string(&app, 150, 24);
    assert!(compact.contains(&spinner));
    assert!(!compact.contains("Running read..."));

    config.chrome.activity_indicator = true;
    app = app.with_tui_config(config);
    app.apply_side_chat_event(AgentEvent::ToolResult {
        call_id: "call_1".into(),
        name: "read".into(),
        content: "fn main() {}".into(),
        is_error: false,
        display: None,
    });
    app.apply_side_chat_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("check cache"), Message::assistant("done")],
    });
    let finished = render_to_string(&app, 150, 24);
    assert!(!finished.contains("Running read..."));
    assert!(!finished.contains("Thinking..."));
    assert!(finished.contains("Ask a side question..."));

    app.handle_paste("next question".into());
    _ = app.handle_key(crate::test_support::key(crossterm::event::KeyCode::Enter));
    let next = render_to_string(&app, 150, 24);
    assert!(next.contains("Thinking... (0s)"));
    assert!(!next.contains("Running read..."));
}

#[test]
fn side_chat_activity_indicator_summarizes_concurrent_tools_and_transitions_on_completion() {
    let base = Instant::now();
    let mut app = test_app().with_messages(vec![Message::user("main")]);
    app.set_task_clock_override(Some(base));
    app.open_side_chat(None, "Concurrent tools".into(), app.messages().to_vec(), 1);
    app.handle_paste("check repo".into());
    _ = app.handle_key(crate::test_support::key(crossterm::event::KeyCode::Enter));

    app.set_task_clock_override(Some(base + Duration::from_secs(1)));
    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({ "path": "src/lib.rs" }),
        summary: Some("src/lib.rs".into()),
    });
    app.set_task_clock_override(Some(base + Duration::from_secs(7)));
    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "grep".into(),
        arguments: serde_json::json!({ "pattern": "main" }),
        summary: Some("main".into()),
    });

    app.set_task_clock_override(Some(base + Duration::from_secs(10)));
    let two_reconciled = render_to_string(&app, 150, 24);
    assert!(
        two_reconciled.contains("Running 2 tools... (10s)"),
        "expected earliest tool elapsed (9s) to reconcile with side turn (10s):\n{two_reconciled}"
    );

    app.apply_side_chat_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "fn main() {}".into(),
        is_error: false,
        display: None,
    });
    let one_remaining = render_to_string(&app, 150, 24);
    assert!(
        one_remaining.contains("Running grep... (turn 10s)"),
        "expected remaining single tool label with 3s vs 10s elapsed:\n{one_remaining}"
    );

    app.apply_side_chat_event(AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "grep".into(),
        content: "src/lib.rs:1".into(),
        is_error: false,
        display: None,
    });
    let none_remaining = render_to_string(&app, 150, 24);
    assert!(
        none_remaining.contains("Thinking... (10s)"),
        "expected Thinking after final concurrent side-chat tool completes:\n{none_remaining}"
    );

    app.apply_side_chat_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("check repo"), Message::assistant("done")],
    });

    let turn2 = base + Duration::from_secs(20);
    app.set_task_clock_override(Some(turn2));
    app.handle_paste("check again".into());
    _ = app.handle_key(crate::test_support::key(crossterm::event::KeyCode::Enter));
    app.set_task_clock_override(Some(turn2 + Duration::from_secs(4)));
    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "c3".into(),
        name: "read".into(),
        arguments: serde_json::json!({ "path": "Cargo.toml" }),
        summary: Some("Cargo.toml".into()),
    });
    app.set_task_clock_override(Some(turn2 + Duration::from_secs(6)));
    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "c4".into(),
        name: "grep".into(),
        arguments: serde_json::json!({ "pattern": "ox" }),
        summary: Some("ox".into()),
    });
    app.set_task_clock_override(Some(turn2 + Duration::from_secs(10)));
    let two_diverged = render_to_string(&app, 150, 24);
    assert!(
        two_diverged.contains("Running 2 tools... (turn 10s)"),
        "expected `(turn 10s)` when side turn exceeds earliest tool elapsed (6s) by >= 2s:\n{two_diverged}"
    );
}

#[test]
fn side_chat_done_and_error_finalize_orphaned_running_tool_calls() {
    let start = Instant::now();
    let mut app = test_app().with_messages(vec![Message::user("main")]);
    app.set_task_clock_override(Some(start));
    app.open_side_chat(None, "Orphan check".into(), app.messages().to_vec(), 1);

    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "call_done".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "a.rs"}),
        summary: Some("a.rs".into()),
    });
    app.set_task_clock_override(Some(start + Duration::from_secs(3)));
    app.apply_side_chat_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("main"), Message::assistant("done")],
    });

    let done_entries = &app.side_chat().expect("side chat").entries;
    assert!(
        done_entries.iter().any(|entry| matches!(
            entry,
            crate::app::TranscriptEntry::ToolCall {
                id,
                status: crate::app::ToolCallStatus::Error(msg),
                duration: Some(elapsed),
                ..
            } if id == "call_done" && !msg.is_empty() && *elapsed == Duration::from_secs(3)
        )),
        "Done must finalize orphaned running tool call with frozen duration: {done_entries:?}"
    );

    let err_start = start + Duration::from_secs(10);
    app.set_task_clock_override(Some(err_start));
    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "call_err".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": "sleep 5"}),
        summary: Some("sleep 5".into()),
    });
    app.set_task_clock_override(Some(err_start + Duration::from_secs(2)));
    app.apply_side_chat_event(AgentEvent::Error("stream disconnected".into()));

    let err_entries = &app.side_chat().expect("side chat").entries;
    assert!(
        err_entries.iter().any(|entry| matches!(
            entry,
            crate::app::TranscriptEntry::ToolCall {
                id,
                status: crate::app::ToolCallStatus::Error(msg),
                duration: Some(elapsed),
                ..
            } if id == "call_err" && msg == "stream disconnected" && *elapsed == Duration::from_secs(2)
        )),
        "Error must finalize orphaned running tool call with frozen duration: {err_entries:?}"
    );
}

#[test]
fn mouse_clicks_switch_focus_and_wheel_scrolls_side_chat_pane() {
    let mut app = test_app().with_messages(vec![Message::user("main")]);
    let mut history = app.messages().to_vec();
    for idx in 0..20 {
        history.push(Message::user(format!("side turn {idx}")));
        history.push(Message::assistant(format!("side reply {idx}")));
    }
    app.open_side_chat(None, "Scroll test".into(), history, 1);

    _ = render_buffer(&app, 120, 24);
    let side_hit = app.hit_map().borrow().hit_test(90, 10);
    assert_eq!(
        side_hit,
        Some(HitTarget::DockPane(crate::app::DockSlot::Right))
    );

    app.handle_mouse(mouse_event(MouseEventKind::ScrollUp, 90, 10));
    assert!(
        app.side_chat().expect("side chat").scroll.offset() > 0,
        "wheel up over SideChatPane must scroll side transcript"
    );

    assert_eq!(app.scroll(), 0, "main transcript scroll must not change");

    app.handle_mouse(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 5));
    app.handle_mouse(mouse_event(MouseEventKind::Up(MouseButton::Left), 10, 5));
    assert!(
        !app.is_side_chat_focused(),
        "clicking main pane must unfocus side chat"
    );

    app.handle_mouse(mouse_event(MouseEventKind::Down(MouseButton::Left), 90, 10));
    app.handle_mouse(mouse_event(MouseEventKind::Up(MouseButton::Left), 90, 10));
    assert!(
        app.is_side_chat_focused(),
        "clicking SideChatPane must focus side chat"
    );
}

#[test]
fn side_chat_header_normalizes_default_and_prefixed_titles() {
    for (raw_title, expected, forbidden) in [
        ("", "Side chat", Some("Side: ")),
        ("Side chat", "Side chat", Some("Side: Side chat")),
        ("side: Audit", "side: Audit", Some("Side: side:")),
        ("Cache audit", "Side: Cache audit", None),
        (
            concat!("\x1b[31m", "side:\x1b[0m\tAudit"),
            "side:    Audit",
            Some("Side: side:"),
        ),
        ("Dirty\x1b]0;osc\x07\tTitle", "Side: Dirty    Title", None),
        ("\x1b[31m\x1b[0m", "Side chat", Some("Side: ")),
    ] {
        let mut app = test_app().with_messages(vec![Message::user("main hello")]);
        app.open_side_chat(None, raw_title.into(), app.messages().to_vec(), 1);
        let rendered = render_to_string(&app, 140, 24);
        assert!(
            !rendered.chars().any(|c| c.is_control() && c != '\n'),
            "raw title {raw_title:?} must not emit control chars:\n{rendered}"
        );
        assert!(
            rendered.contains(expected),
            "raw title {raw_title:?} expected header {expected:?} in:\n{rendered}"
        );
        if let Some(bad) = forbidden {
            assert!(
                !rendered.contains(bad),
                "raw title {raw_title:?} must not render {bad:?} in:\n{rendered}"
            );
        }
    }
}

#[test]
fn render_side_chat_composer_scrolls_vertically_past_max_rows_and_clamps_cursor() {
    let mut app = test_app().with_messages(vec![Message::user("main hello")]);
    app.open_side_chat(None, "Scroll test".into(), app.messages().to_vec(), 1);
    let pasted = (0..6)
        .map(|idx| format!("side-line-{idx}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.handle_paste(pasted);

    let (buf, cursor) = super::render_frame(&app, 120, 24);
    let screen = crate::test_support::buffer_text(&buf);
    assert!(
        screen.contains("side-line-5"),
        "cursor's tail line must be visible in side chat composer:\n{screen}"
    );
    assert!(
        !screen.contains("side-line-0"),
        "top line must scroll out of view in side chat composer:\n{screen}"
    );
    let cursor_row_text = crate::test_support::row_text(&buf, cursor.y);
    assert!(
        cursor_row_text.contains("side-line-5"),
        "cursor y={} should land on side-line-5, got row {cursor_row_text:?}",
        cursor.y
    );
}

const fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}
