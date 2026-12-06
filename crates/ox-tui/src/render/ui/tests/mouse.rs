use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::Message;
use ox_core::session::SessionStore;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use serde_json::json;

use super::super::render;
use crate::app::{App, AppAction, FullscreenMode};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::render::statusline::{StatusLineConfig, StatusLineStyle};
use crate::style::config::{ToolStyle, TuiConfig};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}

fn left_click(col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn wheel(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn render_buffer(app: &App, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

fn row_string(buf: &Buffer, row: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, row)].symbol())
        .collect()
}

fn buffer_to_string(buf: &Buffer) -> String {
    (0..buf.area.height)
        .map(|y| row_string(buf, y))
        .collect::<Vec<_>>()
        .join("\n")
}

fn try_find_text_in_row(buf: &Buffer, row: u16, needle: &str) -> Option<u16> {
    let mut text = String::new();
    let mut col_starts = Vec::with_capacity(usize::from(buf.area.width));
    for x in 0..buf.area.width {
        col_starts.push((text.len(), x));
        text.push_str(buf[(x, row)].symbol());
    }
    let byte_idx = text.find(needle)?;
    col_starts
        .iter()
        .rev()
        .find(|&&(start, _)| start <= byte_idx)
        .map(|&(_, x)| x)
}

fn try_find_text(buf: &Buffer, needle: &str) -> Option<(u16, u16)> {
    for y in 0..buf.area.height {
        if let Some(x) = try_find_text_in_row(buf, y, needle) {
            return Some((x, y));
        }
    }
    None
}

fn find_text(buf: &Buffer, needle: &str) -> (u16, u16) {
    try_find_text(buf, needle).unwrap_or_else(|| {
        panic!(
            "text {needle:?} not found in rendered buffer:\n{}",
            buffer_to_string(buf)
        )
    })
}

fn push_completed_tool_turn(app: &mut App, prompt: &str, tool_name: &str, output: &str) {
    app.submit_user_message(prompt.into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: format!("call-{tool_name}"),
        name: tool_name.into(),
        arguments: json!({"path": "src/main.rs"}),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: format!("call-{tool_name}"),
        name: tool_name.into(),
        content: output.into(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::TextDelta("done".into()));
    let mut messages = app.messages().to_vec();
    messages.push(Message::assistant("done"));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages,
    });
}

fn make_resume_store() -> Arc<Mutex<SessionStore>> {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session("s-first", "Alpha Session", "claude-sonnet", "/work/proj-a")
            .expect("create s-first");
        guard
            .append_message("s-first", &Message::user("first preview prompt"))
            .expect("append s-first");

        guard
            .create_session("s-second", "Beta Session", "claude-sonnet", "/work/proj-a")
            .expect("create s-second");
        for i in 1..=10 {
            guard
                .append_message(
                    "s-second",
                    &Message::user(format!("beta preview line {i:02}")),
                )
                .expect("append s-second user");
            guard
                .append_message(
                    "s-second",
                    &Message::assistant(format!("beta reply line {i:02}")),
                )
                .expect("append s-second assistant");
        }

        guard
            .create_session("s-third", "Gamma Session", "claude-sonnet", "/work/proj-a")
            .expect("create s-third");
        guard
            .append_message("s-third", &Message::user("gamma preview prompt"))
            .expect("append s-third");

        guard
            .create_session("s-other", "Other Project", "gemini-flash", "/work/proj-b")
            .expect("create s-other");
        guard
            .append_message("s-other", &Message::user("other project prompt"))
            .expect("append s-other");
    }
    store
}

fn open_resume_app(store: Arc<Mutex<SessionStore>>) -> App {
    let mut app = App::new("claude-sonnet")
        .with_cwd("/work/proj-a")
        .with_session_id("s-third")
        .with_session_store(store);
    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Resume(_))));
    app
}

#[test]
fn confirm_overlay_clicks_buttons_ignores_wheel_and_dismisses_without_click_through() {
    let mut app = App::new("gemini-4-hydrogen");
    push_completed_tool_turn(&mut app, "run check", "read_file", "line 1\nline 2");
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(app.expanded());

    app.open_overlay(Overlay::confirm("Approve", "Proceed with operation?"));
    let buf = render_buffer(&app, 90, 18);
    let (yes_col, yes_row) = find_text(&buf, "[Yes]");

    assert_eq!(app.handle_mouse(left_click(yes_col, yes_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::Confirmed(true))
    );

    app.open_overlay(Overlay::confirm("Approve", "Proceed with operation?"));
    let buf = render_buffer(&app, 90, 18);
    let (no_col, no_row) = find_text(&buf, "[No]");

    assert_eq!(app.handle_mouse(left_click(no_col, no_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::Confirmed(false))
    );

    app.open_overlay(Overlay::confirm("Approve", "Proceed with operation?"));
    let buf = render_buffer(&app, 90, 18);
    let (yes_col, yes_row) = find_text(&buf, "[Yes]");
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, yes_col, yes_row)),
        None
    );
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, yes_col, yes_row)),
        None
    );

    assert!(matches!(app.overlay(), Some(Overlay::Confirm { .. })));
    assert_eq!(app.scroll(), 0);

    assert_eq!(app.handle_mouse(left_click(tool_col, tool_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(
        app.expanded(),
        "outside click dismissing confirm overlay must not click through to transcript"
    );

    app.open_overlay(Overlay::confirm("Approve", "Proceed with operation?"));
    let buf = render_buffer(&app, 90, 18);
    let (badge_col, badge_row) = find_text(&buf, "expanded");

    assert_eq!(app.handle_mouse(left_click(badge_col, badge_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(
        app.expanded(),
        "outside click dismissing confirm overlay must not click through to statusline"
    );
}

#[test]
fn select_overlay_scrolls_filters_clicks_rows_and_dismisses_without_click_through() {
    let mut app = App::new("gemini-4-hydrogen");
    push_completed_tool_turn(&mut app, "inspect", "read_file", "ok");
    let items: Vec<String> = (0..10).map(|i| format!("option-{i:02}")).collect();
    app.open_overlay(Overlay::select("Choose option", items));
    let buf = render_buffer(&app, 90, 20);
    let (row_col, row_y) = find_text(&buf, "option-00");

    for _ in 0..7 {
        assert_eq!(
            app.handle_mouse(wheel(MouseEventKind::ScrollDown, row_col, row_y)),
            None
        );
    }
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, row_col, row_y)),
        None
    );

    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select { selected: 6, .. })
    ));

    let buf = render_buffer(&app, 90, 20);
    let (target_col, target_row) = find_text(&buf, "option-05");

    assert_eq!(app.handle_mouse(left_click(target_col, target_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::Selected {
            index: 5,
            value: "option-05".into(),
        })
    );

    app.open_overlay(Overlay::select(
        "Filtered",
        vec![
            "alpha-one".into(),
            "beta-two".into(),
            "alpha-three".into(),
            "gamma-four".into(),
        ],
    ));
    type_text(&mut app, "alpha");
    let buf = render_buffer(&app, 90, 20);
    let (filtered_col, filtered_row) = find_text(&buf, "alpha-three");

    assert_eq!(
        app.handle_mouse(left_click(filtered_col, filtered_row)),
        None
    );

    assert!(app.overlay().is_none());
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::Selected {
            index: 2,
            value: "alpha-three".into(),
        })
    );

    app.open_overlay(Overlay::select("Dismiss", vec!["one".into(), "two".into()]));
    let buf = render_buffer(&app, 90, 20);
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    assert_eq!(app.handle_mouse(left_click(tool_col, tool_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(!app.expanded());
}

#[test]
fn palette_overlay_scrolls_clicks_actions_and_dismisses_without_click_through() {
    let mut app = App::new("gemini-4-hydrogen");
    push_completed_tool_turn(&mut app, "inspect", "read_file", "ok");

    type_text(&mut app, "/palette");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 100, 20);
    let (surface_col, surface_row) = find_text(&buf, "Type to filter");

    assert_eq!(
        app.handle_mouse(wheel(
            MouseEventKind::ScrollDown,
            surface_col,
            surface_row + 2
        )),
        None
    );
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Palette { selected: 1, .. })
    ));
    assert_eq!(
        app.handle_mouse(wheel(
            MouseEventKind::ScrollUp,
            surface_col,
            surface_row + 2
        )),
        None
    );
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Palette { selected: 0, .. })
    ));

    type_text(&mut app, "clear-screen");
    let buf = render_buffer(&app, 100, 20);
    let (clear_col, clear_row) = find_text(&buf, "[Ctrl+L]");

    let clear_action = app.handle_mouse(left_click(clear_col, clear_row));

    assert_eq!(clear_action, Some(AppAction::ClearScreen));
    assert!(app.overlay().is_none());

    type_text(&mut app, "/palette");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 100, 20);
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    assert_eq!(app.handle_mouse(left_click(tool_col, tool_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(!app.expanded());

    type_text(&mut app, "/palette");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut app, "/quit");
    let buf = render_buffer(&app, 100, 20);
    let (quit_col, quit_row) = find_text(&buf, "> /quit");

    let quit_action = app.handle_mouse(left_click(quit_col, quit_row));

    assert_eq!(quit_action, Some(AppAction::Quit));
    assert!(app.should_quit());
}

#[test]
fn completion_popup_clicks_candidate_scrolls_and_dismisses_without_click_through() {
    let mut app = App::new("gemini-4-hydrogen");
    for i in 1..=6 {
        app.submit_user_message(format!("turn {i}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(format!("reply {i}\nline b")));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }
    push_completed_tool_turn(&mut app, "tool turn", "read_file", "ok");

    type_text(&mut app, "/");
    let buf = render_buffer(&app, 90, 20);
    let (popup_col, popup_row) = find_text(&buf, "/help");
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, popup_col, popup_row)),
        None
    );
    assert_eq!(
        app.active_trigger().expect("trigger stays open").selected,
        1
    );
    assert_eq!(app.scroll(), 0);

    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, popup_col, popup_row)),
        None
    );
    assert_eq!(
        app.active_trigger().expect("trigger stays open").selected,
        0
    );

    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, tool_col, tool_row)),
        None
    );
    assert!(app.scroll() > 0);
    assert!(app.active_trigger().is_some());

    assert_eq!(app.handle_mouse(left_click(popup_col, popup_row)), None);

    assert_eq!(app.input(), "/help ");
    assert!(app.active_trigger().is_none());

    app.handle_mouse(wheel(MouseEventKind::ScrollDown, tool_col, tool_row));
    assert_eq!(app.scroll(), 0);
    app.set_input(String::new());
    type_text(&mut app, "/");
    let buf = render_buffer(&app, 90, 20);
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    assert_eq!(app.handle_mouse(left_click(tool_col, tool_row)), None);

    assert!(app.active_trigger().is_none());
    assert!(
        !app.expanded(),
        "outside click dismissing completion popup must not click through to transcript"
    );
}

#[test]
fn resume_picker_click_and_double_click_behavior_in_wide_and_narrow_layouts() {
    let cases = [("wide", 120u16, 20u16), ("narrow", 80u16, 20u16)];
    let base = Instant::now();

    for (label, width, height) in cases {
        let store = make_resume_store();
        let mut app = open_resume_app(store);
        let (row1_id, row1_title, row2_id, row2_title) = match app.fullscreen() {
            Some(FullscreenMode::Resume(state)) => {
                let filtered = state.filtered_sessions(app.cwd());
                (
                    filtered[1].id.clone(),
                    filtered[1].title.clone(),
                    filtered[2].id.clone(),
                    filtered[2].title.clone(),
                )
            }
            _ => panic!("{label}: expected resume fullscreen"),
        };
        let buf = render_buffer(&app, width, height);
        let (row1_col, row1_row) = find_text(&buf, &row1_title);
        let (row2_col, row2_row) = find_text(&buf, &row2_title);

        assert_eq!(
            app.handle_mouse_at(left_click(row1_col, row1_row), base),
            None,
            "{label}: first click should only select"
        );
        let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
            panic!("{label}: expected resume fullscreen");
        };
        assert_eq!(state.selected, 1, "{label}: selected row");
        assert_eq!(
            state.preview_session_id.as_deref(),
            Some(row1_id.as_str()),
            "{label}: preview updated on single-click"
        );

        assert_eq!(
            app.handle_mouse_at(
                left_click(row1_col, row1_row),
                base + Duration::from_millis(401)
            ),
            None,
            "{label}: click > 400ms later must not double-click switch"
        );

        assert_eq!(
            app.handle_mouse_at(
                left_click(row2_col, row2_row),
                base + Duration::from_millis(500)
            ),
            None,
            "{label}: clicking a different row within 400ms must not switch"
        );

        let switch_action = app.handle_mouse_at(
            left_click(row2_col, row2_row),
            base + Duration::from_millis(700),
        );
        assert_eq!(
            switch_action,
            Some(AppAction::SwitchSession(row2_id)),
            "{label}: double-click within 400ms must switch session"
        );
        assert!(app.fullscreen().is_none(), "{label}: closes fullscreen");

        let third_click = app.handle_mouse_at(
            left_click(row2_col, row2_row),
            base + Duration::from_millis(800),
        );
        assert_eq!(
            third_click, None,
            "{label}: triple-click must not fire a second switch"
        );
    }
}

#[test]
fn resume_picker_independent_pane_wheel_scroll_and_reset_on_selection_change() {
    let store = make_resume_store();
    let mut app = open_resume_app(store);
    let buf = render_buffer(&app, 120, 14);
    let (beta_col, beta_row) = find_text(&buf, "Beta Session");
    assert_eq!(app.handle_mouse(left_click(beta_col, beta_row)), None);
    let selected_beta = match app.fullscreen() {
        Some(FullscreenMode::Resume(state)) => state.selected,
        _ => panic!("expected resume fullscreen"),
    };

    let buf = render_buffer(&app, 120, 14);
    let (preview_col, preview_row) = find_text(&buf, "You: beta preview line");
    let (list_col, list_row) = find_text(&buf, "Alpha Session");

    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, preview_col, preview_row)),
        None
    );

    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected resume fullscreen");
    };
    assert_eq!(state.selected, selected_beta);
    assert!(
        state.preview_scroll.get() > 0,
        "wheel over preview pane should scroll preview"
    );

    let scrolled_preview = state.preview_scroll.get();
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, preview_col, preview_row)),
        None
    );
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected resume fullscreen");
    };
    assert!(state.preview_scroll.get() < scrolled_preview);

    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, preview_col, preview_row)),
        None
    );
    let scroll_dir = if selected_beta == 0 {
        MouseEventKind::ScrollDown
    } else {
        MouseEventKind::ScrollUp
    };
    assert_eq!(
        app.handle_mouse(wheel(scroll_dir, list_col, list_row)),
        None
    );

    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected resume fullscreen");
    };
    assert_ne!(state.selected, selected_beta);
    assert_eq!(
        state.preview_scroll.get(),
        0,
        "changing selection via list wheel must reset preview_scroll to 0"
    );
}

#[test]
fn resume_picker_scope_badge_and_footer_hints_trigger_actions_and_delete_confirm() {
    let store = make_resume_store();
    let mut app = open_resume_app(Arc::clone(&store));
    let buf = render_buffer(&app, 120, 18);
    let (scope_col, scope_row) = find_text(&buf, "[Current Folder]");

    assert_eq!(app.handle_mouse(left_click(scope_col, scope_row)), None);
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected resume fullscreen");
    };
    assert!(state.all_projects);
    assert_eq!(state.filtered_sessions(app.cwd()).len(), 4);

    let buf = render_buffer(&app, 120, 18);
    let (all_col, all_row) = find_text(&buf, "[All Projects]");
    assert_eq!(app.handle_mouse(left_click(all_col, all_row)), None);
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected resume fullscreen");
    };
    assert!(!state.all_projects);

    let buf = render_buffer(&app, 120, 18);
    let (beta_col, beta_row) = find_text(&buf, "Beta Session");
    assert_eq!(app.handle_mouse(left_click(beta_col, beta_row)), None);

    let buf = render_buffer(&app, 120, 18);
    let (del_col, del_row) = find_text(&buf, "Ctrl+D delete");
    assert_eq!(app.handle_mouse(left_click(del_col, del_row)), None);
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected resume fullscreen");
    };
    assert_eq!(state.confirm_delete.as_deref(), Some("s-second"));

    let buf = render_buffer(&app, 120, 18);
    let (yn_col, yn_row) = find_text(&buf, "[y/N]");
    assert_eq!(app.handle_mouse(left_click(yn_col + 3, yn_row)), None);
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected resume fullscreen");
    };
    assert!(state.confirm_delete.is_none());
    assert!(
        store
            .lock()
            .expect("lock store")
            .get_session("s-second")
            .expect("query")
            .is_some()
    );

    let buf = render_buffer(&app, 120, 18);
    let (del_col, del_row) = find_text(&buf, "Ctrl+D delete");
    assert_eq!(app.handle_mouse(left_click(del_col, del_row)), None);
    let buf = render_buffer(&app, 120, 18);
    let (yn_col, yn_row) = find_text(&buf, "[y/N]");
    assert_eq!(app.handle_mouse(left_click(yn_col + 1, yn_row)), None);
    assert!(
        store
            .lock()
            .expect("lock store")
            .get_session("s-second")
            .expect("query")
            .is_none()
    );

    let buf = render_buffer(&app, 120, 18);
    let (fork_col, fork_row) = find_text(&buf, "Ctrl+F fork");
    let fork_action = app.handle_mouse(left_click(fork_col, fork_row));
    assert!(matches!(fork_action, Some(AppAction::ForkSession(_))));

    let mut app = open_resume_app(Arc::clone(&store));
    let buf = render_buffer(&app, 120, 18);
    let (resume_col, resume_row) = find_text(&buf, "Enter resume");
    let resume_action = app.handle_mouse(left_click(resume_col, resume_row));
    assert!(matches!(resume_action, Some(AppAction::SwitchSession(_))));

    let mut app = open_resume_app(store);
    let buf = render_buffer(&app, 120, 18);
    let (close_col, close_row) = find_text(&buf, "Esc close");
    assert_eq!(app.handle_mouse(left_click(close_col, close_row)), None);
    assert!(app.fullscreen().is_none());
}

fn make_rewind_app() -> App {
    let mut app = App::new("gemini-4-hydrogen");
    for i in 1..=4 {
        app.submit_user_message(format!("user turn {i}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(format!(
            "reply {i} line a\nreply {i} line b\nreply {i} line c"
        )));
        let mut msgs = app.messages().to_vec();
        msgs.push(Message::assistant(format!("reply {i}")));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: msgs,
        });
    }
    app.submit_user_message("user turn 5".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "thought line 1\nthought line 2".into(),
    ));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t-rewind".into(),
        name: "search_code".into(),
        arguments: json!({"query": "hit_map"}),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "t-rewind".into(),
        name: "search_code".into(),
        content: "match 1\nmatch 2".into(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::TextDelta("final reply".into()));
    let mut msgs = app.messages().to_vec();
    msgs.push(Message::assistant("final reply"));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: msgs,
    });
    app
}

#[test]
fn rewind_mode_clicks_turns_toggles_collapsible_blocks_and_footer_hints() {
    let mut app = make_rewind_app();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 108, 14);
    let (tool_col, tool_row) = find_text(&buf, "search_code");
    let (think_col, think_row) = find_text(&buf, "thought line 1");

    assert!(!app.expanded());
    assert_eq!(app.handle_mouse(left_click(tool_col, tool_row)), None);
    assert!(app.expanded());

    let buf = render_buffer(&app, 108, 14);
    let (think_col, think_row) =
        try_find_text(&buf, "thought line 1").unwrap_or((think_col, think_row));
    assert_eq!(app.handle_mouse(left_click(think_col, think_row)), None);
    assert!(!app.expanded());

    for _ in 0..8 {
        assert_eq!(
            app.handle_mouse(wheel(MouseEventKind::ScrollUp, 10, 4)),
            None
        );
    }
    let buf = render_buffer(&app, 108, 14);
    let scroll_before = match app.fullscreen() {
        Some(FullscreenMode::Rewind(state)) => state.scroll.get(),
        _ => panic!("expected rewind fullscreen"),
    };
    assert!(scroll_before > 0);
    let (turn_col, turn_row) = find_text(&buf, "user turn 2");
    let base = Instant::now();

    assert_eq!(
        app.handle_mouse_at(left_click(turn_col, turn_row), base),
        None
    );
    _ = render_buffer(&app, 108, 14);
    let Some(FullscreenMode::Rewind(state)) = app.fullscreen() else {
        panic!("expected rewind fullscreen");
    };
    assert_eq!(state.selected_turn, 1);
    assert_eq!(
        state.scroll.get(),
        scroll_before,
        "single-clicking a user turn must not jump scroll"
    );

    let rewind_action = app.handle_mouse_at(
        left_click(turn_col, turn_row),
        base + Duration::from_millis(200),
    );
    assert_eq!(
        rewind_action,
        Some(AppAction::Rewind {
            turn_index: 1,
            prefill: true,
        })
    );
    assert!(app.fullscreen().is_none());

    app.set_input(String::new());
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 108, 14);
    let (fork_col, fork_row) = find_text(&buf, "f fork");
    let fork_action = app.handle_mouse(left_click(fork_col, fork_row));
    assert_eq!(fork_action, Some(AppAction::Fork(Some(0))));

    app.set_input(String::new());
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 108, 14);
    let (cancel_col, cancel_row) = find_text(&buf, "Esc cancel");
    assert_eq!(app.handle_mouse(left_click(cancel_col, cancel_row)), None);
    assert!(app.fullscreen().is_none());
}

#[test]
fn transcript_clicks_toggle_tool_calls_and_multiline_thinking_but_not_single_line_thinking() {
    let cases = [
        (
            "compact-borderless-bottom",
            ToolStyle::Compact,
            false,
            false,
        ),
        ("card-borderless-bottom", ToolStyle::Card, false, false),
        ("compact-bordered-scrolled", ToolStyle::Compact, true, true),
        ("card-bordered-scrolled", ToolStyle::Card, true, true),
    ];

    for (label, tool_style, bordered, scrolled) in cases {
        let mut cfg = TuiConfig::default();
        cfg.chrome.tool_style = tool_style;
        cfg.chrome.transcript_border = bordered;
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

        app.submit_user_message("start".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta("single line thought".into()));
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "t-1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "lib.rs"}),
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "t-1".into(),
            name: "read_file".into(),
            content: "first out\nsecond out".into(),
            is_error: false,
        });
        app.apply_agent_event(AgentEvent::ThinkingDelta(
            "multi thought alpha\nmulti thought beta".into(),
        ));
        app.apply_agent_event(AgentEvent::TextDelta("final answer".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });

        if scrolled {
            for i in 1..=5 {
                app.submit_user_message(format!("filler {i}"), Vec::new());
                app.apply_agent_event(AgentEvent::TextDelta(format!("filler reply {i}\nextra")));
                app.apply_agent_event(AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                });
            }
            _ = render_buffer(&app, 90, 18);
            for _ in 0..12 {
                app.handle_mouse(wheel(MouseEventKind::ScrollUp, 10, 4));
            }
            assert!(app.scroll() > 0, "{label}: expected scrolled transcript");
        }

        let buf = render_buffer(&app, 90, 18);
        let (single_col, single_row) = find_text(&buf, "single line thought");
        let (tool_col, tool_row) = find_text(&buf, "read_file");

        assert_eq!(app.handle_mouse(left_click(single_col, single_row)), None);
        assert!(
            !app.expanded(),
            "{label}: single-line thinking must not toggle expanded"
        );

        assert_eq!(app.handle_mouse(left_click(tool_col, tool_row)), None);
        assert!(
            app.expanded(),
            "{label}: clicking collapsed tool call must expand"
        );

        let buf = render_buffer(&app, 90, 18);
        let (multi_col, multi_row) = find_text(&buf, "multi thought alpha");
        assert_eq!(app.handle_mouse(left_click(multi_col, multi_row)), None);
        assert!(
            !app.expanded(),
            "{label}: clicking multi-line thinking must collapse"
        );
    }
}

#[test]
fn composer_attachment_chips_click_removes_target_across_wrapped_rows_unless_busy() {
    let mut app = App::new("gemini-4-hydrogen");
    let png_stub = b"\x89PNG\r\n\x1a\nstub";
    app.attach_bytes(png_stub, "image/png", Some("alpha-image.png".into()));
    app.attach_bytes(png_stub, "image/png", Some("beta-image.png".into()));
    assert_eq!(app.pending_attachments().len(), 2);

    let buf = render_buffer(&app, 28, 14);
    let (chip0_col, chip0_row) = find_text(&buf, "alpha-image.png");
    let (_, chip1_row) = find_text(&buf, "beta-image.png");
    assert_ne!(
        chip0_row, chip1_row,
        "narrow composer width should wrap chips across 2 rows"
    );

    assert_eq!(app.handle_mouse(left_click(chip0_col, chip0_row)), None);

    assert_eq!(app.pending_attachments().len(), 1);
    assert!(
        app.pending_attachments()[0]
            .label
            .contains("beta-image.png")
    );

    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    app.attach_bytes(png_stub, "image/png", Some("busy-image.png".into()));
    let before_busy_click = app.pending_attachments().len();
    let buf = render_buffer(&app, 80, 14);
    let (busy_col, busy_row) = find_text(&buf, "busy-image.png");

    assert_eq!(app.handle_mouse(left_click(busy_col, busy_row)), None);

    assert_eq!(
        app.pending_attachments().len(),
        before_busy_click,
        "clicking an attachment chip while busy must not remove it"
    );
}

#[test]
fn statusline_expanded_indicator_toggles_across_styles_and_noop_when_dropped_at_narrow_width() {
    let styles = [
        ("pill", StatusLineStyle::Pill),
        ("plain", StatusLineStyle::Plain),
        ("powerline", StatusLineStyle::Powerline),
    ];

    for (label, style) in styles {
        let status_cfg = StatusLineConfig {
            style,
            ..StatusLineConfig::default()
        };
        let mut app = App::new("gemini-4-hydrogen").with_statusline(status_cfg);
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(app.expanded(), "{label}: starts expanded");

        let buf = render_buffer(&app, 80, 12);
        let (exp_col, exp_row) = find_text(&buf, "expanded");

        assert_eq!(app.handle_mouse(left_click(exp_col, exp_row)), None);
        assert!(
            !app.expanded(),
            "{label}: clicking expanded indicator must toggle expanded off"
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert!(app.expanded());

        let narrow_buf = render_buffer(&app, 22, 12);
        assert!(
            try_find_text(&narrow_buf, "expanded").is_none(),
            "{label}: narrow width should drop expanded segment:\n{}",
            buffer_to_string(&narrow_buf)
        );
        let status_row = narrow_buf.area.height - 1;
        for col in 0..narrow_buf.area.width {
            assert_eq!(app.handle_mouse(left_click(col, status_row)), None);
        }
        assert!(
            app.expanded(),
            "{label}: clicking narrow statusline without expanded segment must not toggle"
        );
    }
}

#[test]
fn shift_modified_mouse_events_are_ignored_and_empty_hit_map_wheel_falls_back() {
    let mut unrendered = App::new("gemini-4-hydrogen");

    assert_eq!(
        unrendered.handle_mouse(wheel(MouseEventKind::ScrollUp, 5, 5)),
        None
    );
    assert_eq!(unrendered.scroll(), 3);
    assert_eq!(
        unrendered.handle_mouse(wheel(MouseEventKind::ScrollDown, 5, 5)),
        None
    );
    assert_eq!(unrendered.scroll(), 0);

    let mut app = App::new("gemini-4-hydrogen");
    push_completed_tool_turn(&mut app, "check", "read_file", "ok");
    let buf = render_buffer(&app, 80, 14);
    let (tool_col, tool_row) = find_text(&buf, "read_file");
    let now = Instant::now();

    assert_eq!(
        app.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tool_col,
                row: tool_row,
                modifiers: KeyModifiers::SHIFT,
            },
            now,
        ),
        None
    );
    assert_eq!(
        app.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: tool_col,
                row: tool_row,
                modifiers: KeyModifiers::SHIFT,
            },
            now,
        ),
        None
    );

    assert!(!app.expanded());
    assert_eq!(app.scroll(), 0);
}
