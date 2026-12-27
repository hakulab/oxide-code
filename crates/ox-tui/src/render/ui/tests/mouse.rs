use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::{formatdoc, indoc};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::compaction::{SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG};
use ox_core::message::{ContentBlock, Message};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginTaskEvent, TaskStartedParams};
use ox_core::session::{ForkPoint, SessionStore};
use ox_core::subagent::TeamEvent;
use ox_core::test_support::{SessionSeed, TEST_MODEL};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use serde_json::json;

use super::{ctrl, key, render_buffer, rounded_box_bounds, row_text, test_app, type_text};
use crate::app::{
    App, AppAction, CODE_BLOCK_COPIED_TTL, CodeBlockId, CodeBlockSurface, EntryViewerSource,
    FullscreenMode, MAX_TASK_PREVIEW_ENTRIES, ResumePreviewTarget, ResumeState, TaskId,
    TranscriptEntry,
};
use crate::input::inspector::{InspectorItem, InspectorState, InspectorStatus};
use crate::input::overlay::{Overlay, OverlayOutcome, PermissionChoice};
use crate::notices::{Notice, NoticeSeverity};
use crate::render::hit_map::HitTarget;
use crate::render::statusline::{
    HitRegionAction, RenderedStatusline, StatusLineConfig, StatusLineOutput, SurfaceHitRegion,
    parse_ansi_lines,
};
use crate::render::ui::{WIDE_SPLIT_MIN_WIDTH, statusline_slot_width};
use crate::style::config::{InputBorderStyle, LayoutSlot, TuiConfig};
use crate::test_support::{
    buffer_text, enqueue_bash_permission, find_text, spawn_subagent_event, test_app_with_sessions,
    try_find_text,
};

#[test]
fn confirm_overlay_clicks_buttons_ignores_wheel_and_dismisses_without_click_through() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "run check", "read_file", "line 1\nline 2");
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(app.expanded());

    app.open_overlay(Overlay::confirm("Approve", "Proceed with operation?"));
    let buf = render_buffer(&app, 90, 18);
    let (yes_col, yes_row) = find_text(&buf, "[Yes]");

    assert_eq!(app.click(left_click(yes_col, yes_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::Confirmed(true))
    );

    app.open_overlay(Overlay::confirm("Approve", "Proceed with operation?"));
    let buf = render_buffer(&app, 90, 18);
    let (no_col, no_row) = find_text(&buf, "[No]");

    assert_eq!(app.click(left_click(no_col, no_row)), None);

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

    assert_eq!(app.click(left_click(tool_col, tool_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(
        app.expanded() && app.expand_overrides().is_empty(),
        "outside click dismissing confirm overlay must not click through to transcript"
    );
}

#[test]
fn permission_overlay_clicks_allow_and_deny_buttons() {
    let mut app = test_app();
    let cases = [
        ("[y] Allow once", PermissionChoice::AllowOnce),
        ("[a] Allow in this session", PermissionChoice::AllowSession),
        ("[n] Deny", PermissionChoice::DenyOnce),
        ("[d] Deny in this session", PermissionChoice::DenySession),
    ];

    for (label, expected) in cases {
        app.open_overlay(Overlay::permission(
            "Permission Required",
            "Allow tool `bash` to run?",
            true,
            Some("bash: cargo test".into()),
        ));
        let buf = render_buffer(&app, 90, 18);
        let (col, row) = find_text(&buf, label);

        assert_eq!(
            app.click(left_click(col, row)),
            None,
            "clicking `{label}` should resolve overlay without emitting an AppAction"
        );
        assert!(
            app.overlay().is_none(),
            "overlay should close for `{label}`"
        );
        assert_eq!(
            app.last_overlay_outcome(),
            Some(&OverlayOutcome::Permission(expected)),
            "outcome mismatch for `{label}`"
        );
    }
}

#[test]
fn select_overlay_scrolls_filters_clicks_rows_and_dismisses_without_click_through() {
    let mut app = test_app();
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
        Some(Overlay::Select { list, .. }) if list.selected == 6
    ));

    let buf = render_buffer(&app, 90, 20);
    let (target_col, target_row) = find_text(&buf, "option-05");

    assert_eq!(app.click(left_click(target_col, target_row)), None);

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

    assert_eq!(app.click(left_click(filtered_col, filtered_row)), None);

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

    assert_eq!(app.click(left_click(tool_col, tool_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(!app.expanded() && app.expand_overrides().is_empty());
}

#[test]
fn palette_overlay_scrolls_clicks_actions_and_dismisses_without_click_through() {
    let mut app = test_app();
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
        Some(Overlay::Palette { list, .. }) if list.selected == 1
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
        Some(Overlay::Palette { list, .. }) if list.selected == 0
    ));

    type_text(&mut app, "clear-screen");
    let buf = render_buffer(&app, 100, 20);
    let (clear_col, clear_row) = find_text(&buf, "[Ctrl+L]");

    let clear_action = app.click(left_click(clear_col, clear_row));

    assert_eq!(clear_action, Some(AppAction::ClearScreen));
    assert!(app.overlay().is_none());

    let history = app.messages().to_vec();
    type_text(&mut app, "/palette");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut app, "clear");
    let buf = render_buffer(&app, 100, 20);
    let (col, row) = find_text(&buf, "Clear the transcript");

    assert_eq!(app.click(left_click(col, row)), Some(AppAction::Clear));
    assert_eq!(app.messages(), history);
    assert!(app.overlay().is_none());

    type_text(&mut app, "/palette");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 100, 20);
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    assert_eq!(app.click(left_click(tool_col, tool_row)), None);

    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(!app.expanded() && app.expand_overrides().is_empty());

    type_text(&mut app, "/palette");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut app, "/quit");
    let buf = render_buffer(&app, 100, 20);
    let (quit_col, quit_row) = find_text(&buf, "›  /quit");

    let quit_action = app.click(left_click(quit_col, quit_row));

    assert_eq!(quit_action, Some(AppAction::Quit));
    assert!(app.should_quit());
}

#[test]
fn overlay_top_margin_dismisses_while_internal_padding_keeps_overlay_open() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "inspect", "read_file", "ok");

    app.open_overlay(Overlay::info(
        "Context",
        indoc! {"
            Line A

            Line B"
        },
        false,
    ));
    let buf = render_buffer(&app, 90, 24);
    let (top_y, bottom_y) = rounded_box_bounds(&buf, "info overlay");
    assert!(top_y > 0 && row_text(&buf, top_y - 1).trim().is_empty());

    assert_eq!(app.click(left_click(4, top_y + 1)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Info { .. })));

    assert_eq!(app.click(left_click(4, bottom_y - 1)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Info { .. })));

    assert_eq!(app.click(left_click(4, top_y - 1)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert!(!app.expanded());

    let items = vec![
        InspectorItem {
            id: "first".into(),
            depth: 0,
            status: InspectorStatus::Ok,
            name: "first".into(),
            tag: None,
            summary: "ok".into(),
            details: vec!["first detail".into()],
            actions: Vec::new(),
        },
        InspectorItem {
            id: "second".into(),
            depth: 0,
            status: InspectorStatus::Ok,
            name: "second".into(),
            tag: None,
            summary: "ok".into(),
            details: vec!["second detail".into()],
            actions: Vec::new(),
        },
    ];
    let mut state = InspectorState::new("Plugins", "empty", items, Vec::new());
    assert!(state.select_index(1));
    app.open_overlay(Overlay::inspector(state));
    let buf = render_buffer(&app, 90, 24);
    let (top_y, bottom_y) = rounded_box_bounds(&buf, "inspector overlay");
    assert!(top_y > 0 && row_text(&buf, top_y - 1).trim().is_empty());

    assert_eq!(app.click(left_click(4, top_y + 1)), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Inspector(state))
            if state.selected_index() == Some(1) && !state.is_expanded("first")
    ));

    assert_eq!(app.click(left_click(4, bottom_y - 1)), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Inspector(state))
            if state.selected_index() == Some(1) && !state.is_expanded("second")
    ));

    assert_eq!(app.click(left_click(4, top_y + 2)), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Inspector(state))
            if state.selected_index() == Some(0) && !state.is_expanded("first")
    ));

    assert_eq!(app.click(left_click(4, top_y - 1)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
}

#[test]
fn completion_popup_clicks_candidate_scrolls_and_dismisses_without_click_through() {
    let mut app = test_app();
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
    for i in 7..=10 {
        app.submit_user_message(format!("turn {i}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(format!("reply {i}\nline b")));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }

    type_text(&mut app, "/");
    let buf = render_buffer(&app, 90, 30);
    let (popup_col, popup_row) = find_text(&buf, "/detach");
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

    let (first_col, first_row) = find_text(&buf, "› /");
    assert!(
        first_row > 0,
        "completion popup should render a top divider"
    );
    assert_eq!(app.click(left_click(first_col, first_row - 1)), None);
    assert!(
        app.active_trigger().is_some(),
        "clicking completion popup top divider must not dismiss or select a candidate"
    );
    assert_eq!(app.input(), "/");
    assert!(!app.expanded() && app.expand_overrides().is_empty());

    assert_eq!(app.click(left_click(popup_col, popup_row)), None);

    assert_eq!(app.input(), "/detach ");
    assert!(app.active_trigger().is_none());

    app.handle_mouse(wheel(MouseEventKind::ScrollDown, tool_col, tool_row));
    assert_eq!(app.scroll(), 0);
    app.set_input(String::new());
    type_text(&mut app, "/");
    let buf = render_buffer(&app, 90, 30);
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    assert_eq!(app.click(left_click(tool_col, tool_row)), None);

    assert!(app.active_trigger().is_none());
    assert!(
        !app.expanded() && app.expand_overrides().is_empty(),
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
        let (row1_id, row1_title, row2_id, row2_title) = {
            let filtered = resume_state(&app).filtered_sessions();
            (
                filtered[1].id.clone(),
                filtered[1].title.clone(),
                filtered[2].id.clone(),
                filtered[2].title.clone(),
            )
        };
        let buf = render_buffer(&app, width, height);
        let (row1_col, row1_row) = find_text(&buf, &row1_title);
        let (row2_col, row2_row) = find_text(&buf, &row2_title);

        assert_eq!(
            app.click_at(left_click(row1_col, row1_row), base),
            None,
            "{label}: first click should only select"
        );
        let state = resume_state(&app);
        assert_eq!(state.selected, 1, "{label}: selected row");
        assert_eq!(
            state.preview_target,
            Some(ResumePreviewTarget::Session(row1_id.clone())),
            "{label}: preview updated on single-click"
        );

        assert_eq!(
            app.click_at(
                left_click(row1_col, row1_row),
                base + Duration::from_millis(401)
            ),
            None,
            "{label}: click > 400ms later must not double-click switch"
        );

        assert_eq!(
            app.click_at(
                left_click(row2_col, row2_row),
                base + Duration::from_millis(500)
            ),
            None,
            "{label}: clicking a different row within 400ms must not switch"
        );

        let switch_action = app.click_at(
            left_click(row2_col, row2_row),
            base + Duration::from_millis(700),
        );
        assert_eq!(
            switch_action,
            Some(AppAction::SwitchSession(row2_id)),
            "{label}: double-click within 400ms must switch session"
        );
        assert!(app.fullscreen().is_none(), "{label}: closes fullscreen");

        let third_click = app.click_at(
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
    assert_eq!(app.click(left_click(beta_col, beta_row)), None);
    let selected_beta = resume_state(&app).selected;

    let buf = render_buffer(&app, 120, 14);
    let (preview_col, preview_row) = find_text(&buf, "beta preview line");
    let (list_col, list_row) = find_text(&buf, "Alpha Session");

    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, preview_col, preview_row)),
        None
    );

    let state = resume_state(&app);
    assert_eq!(state.selected, selected_beta);
    assert!(
        state.preview_scroll.offset() > 0,
        "wheel over preview pane should scroll preview"
    );

    let scrolled_preview = state.preview_scroll.offset();
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, preview_col, preview_row)),
        None
    );
    assert!(resume_state(&app).preview_scroll.offset() < scrolled_preview);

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

    let state = resume_state(&app);
    assert_ne!(state.selected, selected_beta);
    assert_eq!(
        state.preview_scroll.offset(),
        0,
        "changing selection via list wheel must reset preview_scroll to 0"
    );
}

#[test]
fn resume_picker_scope_badge_and_footer_hints_trigger_actions_and_delete_confirm() {
    let store = make_resume_store();
    let mut app = open_resume_app(Arc::clone(&store));
    let buf = render_buffer(&app, 120, 18);
    let (scope_col, scope_row) = find_text(&buf, " Current Folder ");

    assert_eq!(app.click(left_click(scope_col, scope_row)), None);
    let state = resume_state(&app);
    assert!(state.all_projects);
    assert_eq!(state.filtered_sessions().len(), 4);

    let buf = render_buffer(&app, 120, 18);
    let (all_col, all_row) = find_text(&buf, " All Projects ");
    assert_eq!(app.click(left_click(all_col, all_row)), None);
    assert!(!resume_state(&app).all_projects);

    let buf = render_buffer(&app, 120, 18);
    let (beta_col, beta_row) = find_text(&buf, "Beta Session");
    assert_eq!(app.click(left_click(beta_col, beta_row)), None);

    let buf = render_buffer(&app, 120, 18);
    let (del_col, del_row) = find_text(&buf, "Ctrl+D delete");
    assert_eq!(app.click(left_click(del_col, del_row)), None);
    assert_eq!(
        resume_state(&app).confirm_delete.as_deref(),
        Some("s-second")
    );

    let buf = render_buffer(&app, 120, 18);
    let (yn_col, yn_row) = find_text(&buf, "[y/N]");
    assert_eq!(app.click(left_click(yn_col + 3, yn_row)), None);
    assert!(resume_state(&app).confirm_delete.is_none());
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
    assert_eq!(app.click(left_click(del_col, del_row)), None);
    let buf = render_buffer(&app, 120, 18);
    let (yn_col, yn_row) = find_text(&buf, "[y/N]");
    assert_eq!(app.click(left_click(yn_col + 1, yn_row)), None);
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
    let fork_action = app.click(left_click(fork_col, fork_row));
    assert!(matches!(fork_action, Some(AppAction::ForkSession { .. })));

    let mut app = open_resume_app(Arc::clone(&store));
    let buf = render_buffer(&app, 120, 18);
    let (resume_col, resume_row) = find_text(&buf, "Enter resume");
    let resume_action = app.click(left_click(resume_col, resume_row));
    assert!(matches!(resume_action, Some(AppAction::SwitchSession(_))));

    let mut app = open_resume_app(store);
    let buf = render_buffer(&app, 120, 18);
    let (close_col, close_row) = find_text(&buf, "Esc close");
    assert_eq!(app.click(left_click(close_col, close_row)), None);
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_archive_badge_and_footer_action_toggle_archived_state() {
    let store = make_resume_store();
    let mut app = open_resume_app(Arc::clone(&store));

    let buf = render_buffer(&app, 140, 18);
    let (beta_col, beta_row) = find_text(&buf, "Beta Session");
    assert_eq!(app.click(left_click(beta_col, beta_row)), None);

    let buf = render_buffer(&app, 140, 18);
    let (archive_col, archive_row) = find_text(&buf, "Ctrl+A archive");
    assert_eq!(app.click(left_click(archive_col, archive_row)), None);
    assert!(
        store
            .lock()
            .expect("lock store")
            .get_session("s-second")
            .expect("query")
            .expect("session exists")
            .archived_at
            .is_some()
    );

    let buf = render_buffer(&app, 140, 18);
    let (badge_col, badge_row) = find_text(&buf, " Active ");
    assert_eq!(app.click(left_click(badge_col, badge_row)), None);
    assert_eq!(
        resume_state(&app).archive_filter,
        ox_core::session::SessionArchiveFilter::Archived
    );

    let buf = render_buffer(&app, 140, 18);
    let (unarchive_col, unarchive_row) = find_text(&buf, "Ctrl+A unarchive");
    assert_eq!(app.click(left_click(unarchive_col, unarchive_row)), None);
    assert!(
        store
            .lock()
            .expect("lock store")
            .get_session("s-second")
            .expect("query")
            .expect("session exists")
            .archived_at
            .is_none()
    );
}

#[test]
fn resume_picker_filter_chips_right_align_style_overrides_and_fallback_without_bg() {
    let store = make_resume_store();
    let mut app = open_resume_app(Arc::clone(&store));
    let expected_bg = app
        .theme()
        .chrome
        .status_bar
        .bg
        .expect("default theme has status_bar bg");

    let buf = render_buffer(&app, 120, 18);
    let (scope_col, scope_row) = find_text(&buf, " Current Folder ");
    let (archive_col, archive_row) = find_text(&buf, " Active ");
    assert_eq!(scope_row, 0);
    assert_eq!(archive_row, 0);
    assert_eq!(
        buf[(scope_col, scope_row)].bg,
        expected_bg,
        "soft scope chip should use status_bar.bg"
    );
    assert_eq!(
        buf[(archive_col, archive_row)].bg,
        expected_bg,
        "soft archive chip should use status_bar.bg"
    );
    assert_eq!(
        buf[(scope_col + 1, scope_row)].fg,
        app.theme().chrome.muted.fg.unwrap_or_default(),
        "default scope chip should use muted foreground"
    );
    let search_row = row_text(&buf, 0);
    assert!(
        search_row.ends_with(" Current Folder   Active  (3/4)"),
        "chips and count should be right-aligned on search bar: {search_row:?}"
    );

    assert_eq!(app.click(left_click(scope_col, scope_row)), None);
    let buf = render_buffer(&app, 120, 18);
    let (all_col, all_row) = find_text(&buf, " All Projects ");
    assert_eq!(
        buf[(all_col + 1, all_row)].fg,
        app.theme().overlay.title.fg.unwrap_or_default(),
        "override scope chip should use overlay.title foreground"
    );

    // No-bg theme falls back to bracketed labels without background fill.
    let mut no_bg_theme = app.theme().clone();
    no_bg_theme.chrome.status_bar.bg = None;
    let mut no_bg_app = open_resume_app(Arc::clone(&store)).with_theme(no_bg_theme);
    let buf = render_buffer(&no_bg_app, 120, 18);
    let (bracket_col, bracket_row) = find_text(&buf, "[Current Folder]");
    assert_eq!(
        buf[(bracket_col, bracket_row)].bg,
        ratatui::style::Color::Reset
    );
    assert_eq!(no_bg_app.click(left_click(bracket_col, bracket_row)), None);
    assert!(resume_state(&no_bg_app).all_projects);

    // VS16 emoji queries do not underflow search-bar padding and keep right-aligned chips intact.
    let mut emoji_app = open_resume_app(store);
    type_text(&mut emoji_app, &"⚠️❤️".repeat(25));
    for width in [120u16, 80, 50, 40, 20] {
        let buf = render_buffer(&emoji_app, width, 16);
        let row0 = row_text(&buf, 0);
        if width >= 50 {
            assert!(
                row0.ends_with(" Current Folder   Active  (0/4)"),
                "width {width} should keep right-aligned chips for VS16 query: {row0:?}"
            );
        }
    }
}

#[test]
fn resume_picker_renders_inherited_archived_child_badge_and_unarchive_footer() {
    let store = make_resume_store();
    {
        let guard = store.lock().unwrap();
        guard
            .create_child_session(
                "s-child",
                "Inherited Child",
                TEST_MODEL,
                "/work/proj-a",
                "s-second",
            )
            .unwrap();
        guard.archive_session("s-second").unwrap();
    }
    let mut app = open_resume_app(store);
    app.handle_key(key(KeyCode::BackTab));
    type_text(&mut app, "Inherited Child");
    app.handle_key(key(KeyCode::Down));

    let buf = render_buffer(&app, 140, 18);
    let text = buffer_text(&buf);
    assert!(
        text.contains("Inherited Child [fork] [archived]"),
        "expected [archived] badge on inherited-archived child:\n{text}"
    );
    assert!(
        text.contains("Ctrl+A unarchive"),
        "expected unarchive footer hint for inherited-archived child:\n{text}"
    );
}

#[test]
fn resume_picker_chevron_click_toggles_expand_and_collapse() {
    let store = make_resume_store();
    store
        .lock()
        .unwrap()
        .create_child_session(
            "s-child",
            "Nested Child",
            TEST_MODEL,
            "/work/proj-a",
            "s-third",
        )
        .unwrap();
    let mut app = open_resume_app(store);

    let buf = render_buffer(&app, 120, 20);
    let (chevron_col, chevron_row) = find_text(&buf, "▸");

    assert_eq!(app.click(left_click(chevron_col, chevron_row)), None);
    assert!(resume_state(&app).expanded_sessions.contains("s-third"));

    let buf = render_buffer(&app, 120, 20);
    let (chevron_col, chevron_row) = find_text(&buf, "▾");

    assert_eq!(app.click(left_click(chevron_col, chevron_row)), None);
    assert!(!resume_state(&app).expanded_sessions.contains("s-third"));
}

#[test]
fn resume_picker_double_click_and_footer_on_archived_epoch_forks_before_compaction() {
    let store = make_resume_store();
    store
        .lock()
        .unwrap()
        .record_compaction("s-third", 0, "Compacted epoch 1", "manual")
        .unwrap();
    let mut app = open_resume_app(Arc::clone(&store));

    let buf = render_buffer(&app, 120, 20);
    let (chevron_col, chevron_row) = find_text(&buf, "▸");
    assert_eq!(app.click(left_click(chevron_col, chevron_row)), None);

    let buf = render_buffer(&app, 120, 20);
    let (epoch_col, epoch_row) = find_text(&buf, "Epoch 1");
    let base = Instant::now();
    assert_eq!(app.click_at(left_click(epoch_col, epoch_row), base), None);

    let buf = render_buffer(&app, 120, 20);
    let (fork_col, fork_row) = find_text(&buf, "Enter/Ctrl+F fork");
    let footer_fork = app.click_at(
        left_click(fork_col, fork_row),
        base + Duration::from_millis(50),
    );
    let expected = AppAction::ForkSession {
        session_id: "s-third".into(),
        at: ForkPoint::BeforeCompaction(0),
        title: Some("Gamma Session (epoch 1)".into()),
    };
    assert_eq!(footer_fork, Some(expected.clone()));
    assert!(app.fullscreen().is_none());

    let mut app = open_resume_app(store);
    let buf = render_buffer(&app, 120, 20);
    let (chevron_col, chevron_row) = find_text(&buf, "▸");
    assert_eq!(app.click(left_click(chevron_col, chevron_row)), None);

    let buf = render_buffer(&app, 120, 20);
    let (epoch_col, epoch_row) = find_text(&buf, "Epoch 1");
    assert_eq!(app.click_at(left_click(epoch_col, epoch_row), base), None);
    let dbl_action = app.click_at(
        left_click(epoch_col, epoch_row),
        base + Duration::from_millis(200),
    );
    assert_eq!(dbl_action, Some(expected));
    assert!(app.fullscreen().is_none());
}

#[test]
fn rewind_mode_clicks_turns_toggles_collapsible_blocks_and_footer_hints() {
    let mut app = make_rewind_app();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 108, 14);
    let (tool_col, tool_row) = find_text(&buf, "search_code");
    let (think_col, think_row) = find_text(&buf, "thought line 1");

    let tool_idx = tool_entry_idx(app.entries(), "search_code");
    let think_idx = app
        .entries()
        .iter()
        .position(|e| matches!(e, TranscriptEntry::Thinking(t) if t.contains("thought line 1")))
        .expect("thinking entry");

    let rewind_expand = |app: &App| match app.fullscreen() {
        Some(FullscreenMode::Rewind(state)) => state.expand.clone(),
        _ => panic!("expected rewind fullscreen"),
    };

    assert!(!app.expanded() && !rewind_expand(&app).is_expanded(tool_idx));
    assert!(!rewind_expand(&app).is_expanded(think_idx));
    assert_eq!(app.click(left_click(tool_col, tool_row)), None);
    let expand = rewind_expand(&app);
    assert!(!app.expanded() && !app.is_entry_expanded(tool_idx));
    assert!(expand.is_expanded(tool_idx) && !expand.is_expanded(think_idx));

    let buf = render_buffer(&app, 108, 14);
    let (think_col, think_row) =
        try_find_text(&buf, "thought line 1").unwrap_or((think_col, think_row));
    assert_eq!(app.click(left_click(think_col, think_row)), None);
    let expand = rewind_expand(&app);
    assert!(expand.is_expanded(tool_idx) && expand.is_expanded(think_idx));

    let (expand_col, expand_row) = find_text(&buf, "Ctrl+O expand");
    assert_eq!(app.click(left_click(expand_col, expand_row)), None);
    assert!(rewind_expand(&app).default_expanded() && !app.expanded());
    assert!(buffer_text(&render_buffer(&app, 108, 14)).contains("thought line 2"));
    assert_eq!(app.click(left_click(expand_col, expand_row)), None);
    let expand = rewind_expand(&app);
    assert!(!expand.default_expanded() && expand.overrides().is_empty());
    assert!(!buffer_text(&render_buffer(&app, 108, 14)).contains("thought line 2"));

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

    assert_eq!(app.click_at(left_click(turn_col, turn_row), base), None);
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

    let rewind_action = app.click_at(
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
    app.apply_rewind(1, true);

    app.set_input(String::new());
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 108, 14);
    let (fork_col, fork_row) = find_text(&buf, "f fork");
    let fork_action = app.click(left_click(fork_col, fork_row));
    assert_eq!(
        fork_action,
        Some(AppAction::Fork {
            turn_index: Some(0),
            prefill: Some(vec![ContentBlock::Text {
                text: "user turn 1".into(),
            }]),
        })
    );

    app.set_input(String::new());
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let buf = render_buffer(&app, 108, 14);
    let (cancel_col, cancel_row) = find_text(&buf, "Esc/q cancel");
    assert_eq!(app.click(left_click(cancel_col, cancel_row)), None);
    assert!(app.fullscreen().is_none());
}

#[test]
fn transcript_clicks_toggle_tool_calls_and_multiline_thinking_but_not_single_line_thinking() {
    let cases = [("bottom", false), ("scrolled", true)];

    for (label, scrolled) in cases {
        let mut app = test_app();

        app.submit_user_message("start".into(), Vec::new());
        app.apply_agent_event(AgentEvent::ThinkingDelta("single line thought".into()));
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "t-1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "lib.rs"}),
            summary: None,
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "t-1".into(),
            name: "read_file".into(),
            content: "first out\nsecond out".into(),
            is_error: false,
            display: None,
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

        let tool_idx = tool_entry_idx(app.entries(), "read_file");
        let multi_idx = app
            .entries()
            .iter()
            .position(
                |e| matches!(e, TranscriptEntry::Thinking(t) if t.contains("multi thought alpha")),
            )
            .expect("multi-line thinking entry");

        let buf = render_buffer(&app, 90, 18);
        let (single_col, single_row) = find_text(&buf, "single line thought");
        let (tool_col, tool_row) = find_text(&buf, "read_file");

        assert_eq!(app.click(left_click(single_col, single_row)), None);
        assert!(
            !app.expanded()
                && !app.is_entry_expanded(tool_idx)
                && !app.is_entry_expanded(multi_idx),
            "{label}: single-line thinking must not toggle expanded"
        );

        assert_eq!(app.click(left_click(tool_col, tool_row)), None);
        assert!(
            !app.expanded() && app.is_entry_expanded(tool_idx) && !app.is_entry_expanded(multi_idx),
            "{label}: clicking collapsed tool call must expand only that entry"
        );

        let buf = render_buffer(&app, 90, 18);
        let (multi_col, multi_row) = find_text(&buf, "multi thought alpha");
        assert_eq!(app.click(left_click(multi_col, multi_row)), None);
        assert!(
            app.is_entry_expanded(tool_idx) && app.is_entry_expanded(multi_idx),
            "{label}: clicking multi-line thinking must expand it independently"
        );

        let buf = render_buffer(&app, 90, 18);
        let (multi_col, multi_row) = find_text(&buf, "multi thought alpha");
        assert_eq!(app.click(left_click(multi_col, multi_row)), None);
        assert!(
            app.is_entry_expanded(tool_idx) && !app.is_entry_expanded(multi_idx),
            "{label}: clicking expanded multi-line thinking again must collapse only that entry"
        );
    }
}

#[test]
fn clicking_readonly_statusline_does_not_toggle_expanded() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    app.set_statusline_lines(parse_ansi_lines(["model  expanded"]));
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(app.expanded(), "starts expanded");

    let buf = render_buffer(&app, 80, 12);
    let (exp_col, exp_row) = find_text(&buf, "expanded");

    assert_eq!(app.click(left_click(exp_col, exp_row)), None);
    assert!(
        app.expanded(),
        "clicking non-interactive statusline segments must not toggle expanded"
    );
}

#[test]
fn clicking_statusline_context_region_opens_and_second_click_dismisses_overlay() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    let line = "model  21%  expanded";
    let ctx_start = u16::try_from(line.find("21%").expect("context label")).expect("fits u16");
    app.set_statusline_output(RenderedStatusline::from_output(&StatusLineOutput {
        lines: vec![line.to_owned()],
        regions: vec![SurfaceHitRegion {
            row: 0,
            col: ctx_start,
            width: 3,
            height: 1,
            action: HitRegionAction::SlashCommand {
                command: "/context".to_owned(),
            },
        }],
    }));

    let buf = render_buffer(&app, 80, 14);
    let (model_col, status_row) = find_text(&buf, "model");
    let (ctx_col, ctx_row) = find_text(&buf, "21%");
    assert_eq!(ctx_row, status_row);

    assert_eq!(app.click(left_click(model_col, status_row)), None);
    assert!(
        app.overlay().is_none(),
        "clicking a non-context statusline segment must not open the context overlay"
    );

    assert_eq!(app.click(left_click(ctx_col, ctx_row)), None);
    match app.overlay() {
        Some(Overlay::Info { title, .. }) => assert_eq!(title, "Context Breakdown"),
        other => panic!("expected Context Breakdown info overlay, got {other:?}"),
    }

    _ = render_buffer(&app, 80, 14);
    assert_eq!(app.click(left_click(ctx_col, ctx_row)), None);
    assert!(
        app.overlay().is_none(),
        "clicking the statusline context region again should dismiss the overlay"
    );
}

#[test]
fn clicking_statusline_context_in_narrow_fullscreen_side_pane_preserves_focus() {
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    assert!(
        app.tui_config()
            .layout
            .slots
            .contains(&LayoutSlot::Statusline)
    );
    _ = app.open_diff_pane(true);
    assert!(app.is_diff_pane_focused());
    app.set_statusline_output(RenderedStatusline::from_output(&StatusLineOutput {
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
    }));

    let narrow_width = WIDE_SPLIT_MIN_WIDTH - 20;
    let buf = render_buffer(&app, narrow_width, 14);
    let (ctx_col, ctx_row) = find_text(&buf, "21%");
    assert_eq!(ctx_row, 13);

    assert_eq!(app.click(left_click(ctx_col, ctx_row)), None);
    match app.overlay() {
        Some(Overlay::Info { title, .. }) => assert_eq!(title, "Context Breakdown"),
        other => panic!("expected Context Breakdown info overlay, got {other:?}"),
    }

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
    assert!(
        app.is_diff_pane_focused(),
        "dismissing Context Breakdown from narrow fullscreen side pane must preserve DiffPane focus"
    );

    let reopened_buf = render_buffer(&app, narrow_width, 14);
    let (ctx_col, ctx_row) = find_text(&reopened_buf, "21%");
    assert_eq!(app.click(left_click(ctx_col, ctx_row)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Info { .. })));

    _ = render_buffer(&app, narrow_width, 14);
    assert_eq!(app.click(left_click(ctx_col, ctx_row)), None);
    assert!(app.overlay().is_none());
    assert!(
        app.is_diff_pane_focused(),
        "clicking outside to dismiss Context Breakdown must preserve DiffPane focus"
    );
}

#[test]
fn clicking_right_aligned_statusline_context_in_wide_side_pane_split_preserves_focus() {
    let term_width = WIDE_SPLIT_MIN_WIDTH + 20;
    let mut app = test_app().with_statusline(StatusLineConfig::default());
    assert_eq!(statusline_slot_width(&app, term_width), term_width);

    _ = app.open_diff_pane(true);
    assert!(app.is_diff_pane_focused());
    assert_eq!(
        statusline_slot_width(&app, WIDE_SPLIT_MIN_WIDTH - 1),
        WIDE_SPLIT_MIN_WIDTH - 1
    );

    let slot_width = statusline_slot_width(&app, term_width);
    assert!(slot_width < term_width);

    let left = "model";
    let right = "21%";
    let gap = usize::from(slot_width) - left.len() - right.len();
    let line = format!("{left}{}{right}", " ".repeat(gap));
    let ctx_col_local = slot_width - u16::try_from(right.len()).expect("fits u16");
    app.set_statusline_output(RenderedStatusline::from_output(&StatusLineOutput {
        lines: vec![line],
        regions: vec![SurfaceHitRegion {
            row: 0,
            col: ctx_col_local,
            width: 3,
            height: 1,
            action: HitRegionAction::SlashCommand {
                command: "/context".to_owned(),
            },
        }],
    }));

    let buf = render_buffer(&app, term_width, 16);
    let split_x = (0..term_width)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff pane border");
    assert_eq!(
        slot_width,
        split_x - 1,
        "statusline_slot_width must match rendered main column width"
    );

    let (ctx_col, ctx_row) = find_text(&buf, right);
    assert_eq!(ctx_col, ctx_col_local);
    assert_eq!(ctx_col + 3, slot_width);

    assert_eq!(app.click(left_click(ctx_col, ctx_row)), None);
    match app.overlay() {
        Some(Overlay::Info { title, .. }) => assert_eq!(title, "Context Breakdown"),
        other => panic!("expected Context Breakdown info overlay, got {other:?}"),
    }

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
    assert!(
        app.is_diff_pane_focused(),
        "clicking right-aligned statusline context in wide split must not steal DiffPane focus"
    );
}

#[test]
fn clicking_allowlisted_statusline_commands_dispatches_model_effort_resume_and_diff() {
    let line = "repo  main  model  high";
    let region_for = |needle: &str, command: &str| SurfaceHitRegion {
        row: 0,
        col: u16::try_from(line.find(needle).expect("label present")).expect("fits u16"),
        width: u16::try_from(needle.len()).expect("fits u16"),
        height: 1,
        action: HitRegionAction::SlashCommand {
            command: command.to_owned(),
        },
    };
    let rendered = RenderedStatusline::from_output(&StatusLineOutput {
        lines: vec![line.to_owned()],
        regions: vec![
            region_for("repo", "/resume"),
            region_for("main", "/diff"),
            region_for("model", "/model"),
            region_for("high", "/effort"),
        ],
    });

    // Clicking /model dispatches /model through the command prefix.
    let mut model_app = test_app().with_statusline(StatusLineConfig::default());
    model_app.set_statusline_output(rendered.clone());
    let buf = render_buffer(&model_app, 80, 14);
    let (model_col, status_row) = find_text(&buf, "model");
    assert_eq!(model_app.click(left_click(model_col, status_row)), None);
    let model_notice = model_app
        .notices()
        .primary()
        .expect("clicking /model should dispatch /model");
    assert_eq!(
        model_notice.message,
        "Model switching is unavailable in this session"
    );

    // Clicking /effort opens the reasoning effort selector overlay.
    let mut effort_app = test_app().with_statusline(StatusLineConfig::default());
    effort_app.set_statusline_output(rendered.clone());
    let buf = render_buffer(&effort_app, 80, 14);
    let (effort_col, _) = find_text(&buf, "high");
    assert_eq!(effort_app.click(left_click(effort_col, status_row)), None);
    let effort_overlay = effort_app.overlay();
    assert!(
        matches!(
            effort_overlay,
            Some(Overlay::Select { title, .. }) if title == "Reasoning effort"
        ),
        "clicking /effort should open Reasoning effort selector overlay, got {effort_overlay:?}"
    );

    // Clicking /diff dispatches the diff command action.
    let mut diff_app = test_app().with_statusline(StatusLineConfig::default());
    diff_app.set_statusline_output(rendered.clone());
    let buf = render_buffer(&diff_app, 80, 14);
    let (diff_col, _) = find_text(&buf, "main");
    let diff_action = diff_app.click(left_click(diff_col, status_row));
    assert!(
        matches!(diff_action, Some(AppAction::RefreshDiff { .. })),
        "clicking /diff should dispatch RefreshDiff, got {diff_action:?}"
    );

    // Clicking /resume opens the fullscreen resume picker.
    let (mut resume_app, _store) =
        test_app_with_sessions([SessionSeed::new("s-1").working_dir("/repo/ox")]);
    resume_app = resume_app
        .with_statusline(StatusLineConfig::default())
        .with_cwd("/repo/ox")
        .with_session_id("s-1");
    resume_app.set_statusline_output(rendered);
    let buf = render_buffer(&resume_app, 80, 14);
    let (resume_col, _) = find_text(&buf, "repo");
    assert_eq!(resume_app.click(left_click(resume_col, status_row)), None);
    let resume_fullscreen = resume_app.fullscreen();
    assert!(
        matches!(resume_fullscreen, Some(FullscreenMode::Resume(_))),
        "clicking /resume should open FullscreenMode::Resume, got {resume_fullscreen:?}"
    );
}

#[test]
fn shift_modified_mouse_events_are_ignored_and_empty_hit_map_wheel_falls_back() {
    let mut unrendered = test_app();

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
    assert_eq!(
        unrendered.handle_mouse(wheel(MouseEventKind::ScrollDown, 5, 5)),
        None
    );
    assert_eq!(unrendered.scroll(), 0);

    let mut app = test_app();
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

    assert!(!app.expanded() && app.expand_overrides().is_empty());
    assert_eq!(app.scroll(), 0);
}

#[test]
fn non_left_mouse_clicks_and_drag_events_are_ignored() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "check", "read_file", "ok");
    let buf = render_buffer(&app, 80, 14);
    let (tool_col, tool_row) = find_text(&buf, "read_file");

    let ignored = [
        ("right click", MouseEventKind::Down(MouseButton::Right)),
        ("middle click", MouseEventKind::Down(MouseButton::Middle)),
        ("left release", MouseEventKind::Up(MouseButton::Left)),
        ("left drag", MouseEventKind::Drag(MouseButton::Left)),
        ("mouse move", MouseEventKind::Moved),
    ];

    for (name, kind) in ignored {
        assert_eq!(
            app.handle_mouse(MouseEvent {
                kind,
                column: tool_col,
                row: tool_row,
                modifiers: KeyModifiers::NONE,
            }),
            None,
            "{name}: should return None"
        );
        assert!(
            !app.expanded() && app.expand_overrides().is_empty(),
            "{name}: must not toggle tool call expansion"
        );
    }
}

#[test]
fn clicking_task_finished_toggle_expands_and_collapses_with_focus_tracking() {
    let mut app = test_app();
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "audit",
        ox_core::subagent::TeammateState::Running,
    ));
    app.apply_team_event(spawn_subagent_event(
        "tester",
        "",
        ox_core::subagent::TeammateState::Completed,
    ));

    let buf = render_buffer(&app, 80, 12);
    let (toggle_col, toggle_row) = find_text(&buf, "1 completed");
    assert_eq!(app.click(left_click(toggle_col, toggle_row)), None);
    assert!(!app.is_task_strip_focused());
    assert_eq!(app.task_strip_items().len(), 3);

    let unfocused_expanded_buf = render_buffer(&app, 80, 14);
    let (unfocused_toggle_col, unfocused_toggle_row) =
        find_text(&unfocused_expanded_buf, "1 completed");
    assert_eq!(
        app.click(left_click(unfocused_toggle_col, unfocused_toggle_row)),
        None
    );
    assert!(!app.is_task_strip_focused());
    assert_eq!(app.task_strip_items().len(), 2);

    assert!(app.focus_task_strip());
    let focused_buf = render_buffer(&app, 80, 12);
    let (focused_toggle_col, focused_toggle_row) = find_text(&focused_buf, "1 completed");
    assert_eq!(
        app.click(left_click(focused_toggle_col, focused_toggle_row)),
        None
    );
    assert!(
        app.is_task_strip_focused(),
        "clicking finished summary toggle should preserve task strip focus"
    );
    assert_eq!(app.task_strip_items().len(), 3);
    assert!(app.fullscreen().is_none());

    let expanded_focused_buf = render_buffer(&app, 80, 14);
    let (away_col, away_row) = find_text(&expanded_focused_buf, "Ask anything...");
    assert_eq!(app.click(left_click(away_col, away_row)), None);
    assert!(!app.is_task_strip_focused());
    assert_eq!(app.task_strip_items().len(), 2);
}

#[test]
fn clicking_subagent_chip_opens_fullscreen_preview_and_handles_preview_mouse_events() {
    let mut app = test_app();
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "audit",
        ox_core::subagent::TeammateState::Running,
    ));
    app.apply_team_event(spawn_subagent_event(
        "tester",
        "",
        ox_core::subagent::TeammateState::Completed,
    ));

    let buf = render_buffer(&app, 80, 12);
    let (_, prompt_row) = find_text(&buf, "Ask anything...");
    let (first_col, strip_row) = find_text(&buf, "reviewer");
    let (toggle_col, toggle_row) = find_text(&buf, "1 completed");
    assert_eq!(toggle_row, strip_row + 1);
    assert!(
        strip_row > prompt_row,
        "task strip row {strip_row} must appear below composer row {prompt_row}"
    );

    assert_eq!(app.click(left_click(toggle_col, toggle_row)), None);
    let expanded_buf = render_buffer(&app, 80, 14);
    let (second_col, second_row) = find_text(&expanded_buf, "tester");
    assert_eq!(app.click(left_click(second_col, second_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert_eq!(state.task_id, TaskId::Subagent("tester".into()));
        }
        other => panic!("expected TaskPreview for tester, got {other:?}"),
    }

    let preview_buf = render_buffer(&app, 80, 12);
    let (close_col, close_row) = find_text(&preview_buf, "Esc/q close");
    assert_eq!(app.click(left_click(close_col, close_row)), None);
    assert!(app.fullscreen().is_none());

    _ = render_buffer(&app, 80, 12);
    assert_eq!(app.click(left_click(first_col, strip_row)), None);
    assert_eq!(app.selected_task_index(), Some(0));
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert_eq!(state.task_id, TaskId::Subagent("reviewer".into()));
        }
        other => panic!("expected TaskPreview for reviewer, got {other:?}"),
    }

    let active_buf = render_buffer(&app, 80, 12);
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollUp, 10, 5)),
        None
    );
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => assert!(state.scroll.offset() > 0),
        other => panic!("expected TaskPreview after wheel scroll, got {other:?}"),
    }
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, 10, 5)),
        None
    );
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => assert_eq!(state.scroll.offset(), 0),
        other => panic!("expected TaskPreview after wheel down, got {other:?}"),
    }

    let (expand_col, expand_row) = find_text(&active_buf, "Ctrl+O expand");
    assert_eq!(app.click(left_click(expand_col, expand_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => assert!(state.expand.default_expanded()),
        other => panic!("expected TaskPreview after expand click, got {other:?}"),
    }

    let (msg_col, msg_row) = find_text(&active_buf, "m message");
    assert_eq!(app.click(left_click(msg_col, msg_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert_eq!(state.message_draft.as_deref(), Some(""));
        }
        other => panic!("expected TaskPreview after message click, got {other:?}"),
    }
    app.handle_key(key(KeyCode::Esc));

    let active_buf = render_buffer(&app, 80, 12);
    let (kill_col, kill_row) = find_text(&active_buf, "k cancel");
    assert_eq!(
        app.click(left_click(kill_col, kill_row)),
        Some(AppAction::CancelTask(TaskId::Subagent("reviewer".into())))
    );

    let (switch_col, switch_row) = find_text(&active_buf, "←/→ switch");
    assert_eq!(app.click(left_click(switch_col, switch_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert_eq!(state.task_id, TaskId::Subagent("tester".into()));
        }
        other => panic!("expected TaskPreview switched to tester, got {other:?}"),
    }
}

#[test]
fn clicking_notice_bar_opens_plugin_status_overlay_and_wheel_scrolls_it() {
    let mut app = test_app();
    app.mark_plugin_unavailable("broken");

    let buf = render_buffer(&app, 90, 20);
    let (notice_col, notice_row) = find_text(&buf, "1 plugin unavailable");

    assert_eq!(app.click(left_click(notice_col, notice_row)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));

    let overlay_buf = render_buffer(&app, 90, 20);
    let text = buffer_text(&overlay_buf);
    assert!(text.contains("Plugins"));
    assert!(text.contains("broken"));

    let (panel_col, panel_row) = find_text(&overlay_buf, "broken");
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, panel_col, panel_row)),
        None
    );
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
}

#[test]
fn clicking_dismissible_notice_dismisses_and_advances_queue_without_opening_overlay() {
    let mut app = test_app();
    app.notices_mut().upsert(
        Notice::new(
            "clipboard.copy",
            NoticeSeverity::Info,
            "Copied to clipboard",
        )
        .with_default_action_hint()
        .queued(),
    );
    app.notices_mut().upsert(
        Notice::new("task.cancel.error", NoticeSeverity::Error, "Cancel failed")
            .with_default_action_hint()
            .queued(),
    );

    let first_buf = render_buffer(&app, 90, 20);
    let first_text = buffer_text(&first_buf);
    assert!(
        first_text.contains("Copied to clipboard · click to dismiss (+1)"),
        "expected dismissible toast with hint and (+1) in:\n{first_text}"
    );
    let (col, row) = find_text(&first_buf, "Copied to clipboard");

    assert_eq!(app.click(left_click(col, row)), None);
    assert!(
        app.overlay().is_none(),
        "dismissible notice click must not open plugin status overlay"
    );
    assert_eq!(
        app.notices().primary().map(|n| n.key.as_str()),
        Some("task.cancel.error")
    );

    let second_buf = render_buffer(&app, 90, 20);
    let (col2, row2) = find_text(&second_buf, "Cancel failed");
    assert_eq!(app.click(left_click(col2, row2)), None);
    assert!(app.notices().is_empty());
}

#[test]
fn double_clicking_rewind_turn_confirms_rewind_and_transcript_click_toggles_expand() {
    let mut app = make_rewind_app();
    push_completed_tool_turn(
        &mut app,
        "extra",
        "read_file",
        indoc! {"
            line 1
            line 2
            line 3"
        },
    );
    let tool_idx = tool_entry_idx(app.entries(), "read_file");
    let main_buf = render_buffer(&app, 90, 24);
    let (toggle_col, toggle_row) = find_text(&main_buf, "read_file");
    assert!(!app.expanded());
    assert!(!app.is_entry_expanded(tool_idx));
    assert_eq!(app.click(left_click(toggle_col, toggle_row)), None);
    assert!(!app.expanded());
    assert!(app.is_entry_expanded(tool_idx));

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let rewind_buf = render_buffer(&app, 90, 24);
    let (turn_col, turn_row) = find_text(&rewind_buf, "user turn 5");
    let t0 = Instant::now();
    assert_eq!(app.click_at(left_click(turn_col, turn_row), t0), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));

    assert_eq!(
        app.click_at(
            left_click(turn_col, turn_row),
            t0 + Duration::from_millis(100)
        ),
        Some(AppAction::Rewind {
            turn_index: 4,
            prefill: true,
        })
    );
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_footer_clicks_toggle_preview_start_rename_and_inspector_clicks_row() {
    let store = make_resume_store();
    let mut app = open_resume_app(store);

    let buf = render_buffer(&app, 86, 24);
    let was_preview = resume_state(&app).show_preview;
    let (preview_col, preview_row) = find_text(&buf, "Ctrl+E preview");
    assert_eq!(app.click(left_click(preview_col, preview_row)), None);
    assert_eq!(resume_state(&app).show_preview, !was_preview);

    let buf2 = render_buffer(&app, 126, 24);
    let (rename_col, rename_row) = find_text(&buf2, "Ctrl+R rename");
    assert_eq!(app.click(left_click(rename_col, rename_row)), None);
    assert!(resume_state(&app).renaming.is_some());

    let mut insp_app = test_app();
    insp_app.mark_plugin_unavailable("alpha");
    insp_app.mark_plugin_unavailable("beta");
    let notice_buf = render_buffer(&insp_app, 90, 20);
    let (notice_col, notice_row) = find_text(&notice_buf, "plugins unavailable");
    assert_eq!(insp_app.click(left_click(notice_col, notice_row)), None);
    assert!(matches!(
        insp_app.overlay(),
        Some(Overlay::Inspector(s)) if s.selected_index() == Some(0)
    ));

    let overlay_buf = render_buffer(&insp_app, 90, 20);
    let (beta_col, beta_row) = find_text(&overlay_buf, "beta");
    assert_eq!(insp_app.click(left_click(beta_col, beta_row)), None);
    assert!(matches!(
        insp_app.overlay(),
        Some(Overlay::Inspector(s)) if s.selected_index() == Some(1)
    ));
}

#[test]
fn clicking_quit_pending_notice_dismisses_only_quit_without_triggering_underlying_toast() {
    let mut app = test_app();
    app.mark_plugin_unavailable("broken");
    assert_eq!(app.handle_key(ctrl('c')), None);

    let buf = render_buffer(&app, 90, 20);
    let (col, row) = find_text(&buf, "Press Ctrl+C again to exit");

    assert_eq!(app.click(left_click(col, row)), None);
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(
        app.overlay().is_none(),
        "clicking quit.pending pill must not fall through to underlying plugin notice"
    );
    assert_eq!(
        app.notices().primary().map(|n| n.key.as_str()),
        Some("plugin.unavailable")
    );
}

#[test]
fn clicking_code_block_copy_button_copies_raw_code_across_wraps_and_scroll() {
    let mut app = test_app();
    app.submit_user_message("show snippets".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            This introductory paragraph is intentionally long enough to wrap across multiple visual lines before the first fenced code block appears.

            ```rust
            let x = 1;
            let y = 2;
            ```

            Middle spacer line 1.

            Middle spacer line 2.

            Middle spacer line 3.

            ```
            echo ok
            ```
        "}
        .into(),
    ));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    // Bottom of transcript shows the second (unlabeled) code block.
    let bottom_buf = render_buffer(&app, 50, 14);
    let (copy2_col, copy2_row) = find_text(&bottom_buf, "⧉ copy");
    assert_eq!(
        app.click(left_click(copy2_col, copy2_row)),
        Some(AppAction::CopyCodeBlock {
            block: CodeBlockId {
                surface: CodeBlockSurface::Transcript,
                entry_idx: 1,
                block_idx: 1,
            },
            text: "echo ok\n".into(),
        })
    );

    // Scroll up to reveal the first (`rust`) code block after wrapped intro lines.
    for _ in 0..5 {
        assert_eq!(
            app.handle_mouse(wheel(MouseEventKind::ScrollUp, 5, 2)),
            None
        );
    }
    let top_buf = render_buffer(&app, 50, 14);
    let (lang_col, lang_row) = find_text(&top_buf, "╭─ rust");
    let (copy1_col, copy1_row) = find_text(&top_buf, "⧉ copy");
    assert_eq!(copy1_row, lang_row);
    assert_eq!(
        app.click(left_click(lang_col, lang_row)),
        None,
        "clicking language label outside the copy button must not copy"
    );
    assert_eq!(
        app.click(left_click(copy1_col, copy1_row)),
        Some(AppAction::CopyCodeBlock {
            block: CodeBlockId {
                surface: CodeBlockSurface::Transcript,
                entry_idx: 1,
                block_idx: 0,
            },
            text: indoc! {"
                let x = 1;
                let y = 2;
            "}
            .into(),
        })
    );

    // Narrow viewport omits the copy affordance without registering a hit target.
    let narrow_buf = render_buffer(&app, 12, 14);
    let narrow_text = buffer_text(&narrow_buf);
    assert!(
        !narrow_text.contains("⧉ copy"),
        "narrow viewport should omit copy button:\n{narrow_text}"
    );
    let (_, narrow_row) = find_text(&narrow_buf, "╭─ rust");
    assert_eq!(app.click(left_click(11, narrow_row)), None);
}

#[test]
fn clicking_code_block_copy_button_works_in_side_chat_task_preview_and_compaction_summary() {
    // Side Chat pane (wide split with non-zero pane `area.x`).
    let mut side_app = test_app().with_messages(vec![
        Message::user("main hello"),
        Message::assistant("main reply"),
    ]);
    side_app.open_side_chat(
        Some("child-1".into()),
        "Code audit".into(),
        side_app.messages().to_vec(),
        2,
    );
    side_app.apply_side_chat_event(AgentEvent::TextDelta(
        indoc! {"
            ```rust
            side_fn();
            ```
        "}
        .into(),
    ));

    let side_buf = render_buffer(&side_app, 120, 20);
    let (side_col, side_row) = find_text(&side_buf, "⧉ copy");
    assert!(
        side_col > 60,
        "side chat copy button should render in right split pane (col={side_col})"
    );
    assert_eq!(
        side_app.click(left_click(side_col, side_row)),
        Some(copy_block_action(
            CodeBlockSurface::SideChat,
            1,
            0,
            "side_fn();\n"
        ))
    );

    // Fullscreen Task Preview.
    let mut task_app = test_app();
    task_app.apply_team_event(spawn_subagent_event(
        "worker",
        "check",
        ox_core::subagent::TeammateState::Running,
    ));
    task_app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker".into(),
        event: AgentEvent::TextDelta(
            indoc! {"
                ```rust
                task_fn();
                ```
            "}
            .into(),
        ),
    });
    let strip_buf = render_buffer(&task_app, 80, 14);
    let (chip_col, chip_row) = find_text(&strip_buf, "worker");
    assert_eq!(task_app.click(left_click(chip_col, chip_row)), None);
    assert!(matches!(
        task_app.fullscreen(),
        Some(FullscreenMode::TaskPreview(_))
    ));

    let preview_buf = render_buffer(&task_app, 80, 14);
    let (preview_col, preview_row) = find_text(&preview_buf, "⧉ copy");
    assert_eq!(
        task_app.click(left_click(preview_col, preview_row)),
        Some(copy_block_action(
            CodeBlockSurface::TaskPreview,
            0,
            0,
            "task_fn();\n"
        ))
    );

    // Expanded Compaction Summary: copy button wins painter's order over TranscriptToggleEntry.
    let mut compact_app = test_app().with_messages(vec![compaction_summary_message(indoc! {"
        Earlier context summary:

        ```rust
        compacted();
        ```
    "})]);
    compact_app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(compact_app.expanded() && compact_app.is_entry_expanded(0));

    let compact_buf = render_buffer(&compact_app, 80, 18);
    let (copy_col, copy_row) = find_text(&compact_buf, "⧉ copy");
    assert_eq!(
        compact_app.click(left_click(copy_col, copy_row)),
        Some(copy_block_action(
            CodeBlockSurface::Transcript,
            0,
            0,
            "compacted();\n"
        ))
    );
    assert!(
        compact_app.is_entry_expanded(0),
        "clicking copy button inside expanded compaction summary must not collapse it"
    );

    let (header_col, header_row) = find_text(&compact_buf, "Compaction summary");
    assert_eq!(compact_app.click(left_click(header_col, header_row)), None);
    assert!(compact_app.expanded() && !compact_app.is_entry_expanded(0));
}

#[test]
fn code_block_copy_feedback_scopes_to_clicked_block_switches_targets_and_reverts_after_ttl() {
    let mut app = test_app();
    app.submit_user_message("two blocks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            ```rust
            first();
            ```

            ```sh
            second
            ```
        "}
        .into(),
    ));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    let width = 50;
    let initial = render_buffer(&app, width, 18);
    let (_, row1) = find_text(&initial, "╭─ rust");
    let (_, row2) = find_text(&initial, "╭─ sh");
    let (copy1_col, copy1_row) = find_text_on_row(&initial, row1, "⧉ copy");
    let (copy2_col, copy2_row) = find_text_on_row(&initial, row2, "⧉ copy");
    assert_eq!(copy1_row, row1);
    assert_eq!(copy2_row, row2);
    let right_edge = copy1_col + label_width_u16("⧉ copy");
    let cached_len_before = app.markdown_caches().borrow()[1].cached_len();

    let Some(AppAction::CopyCodeBlock { block: block1, .. }) =
        app.click(left_click(copy1_col, copy1_row))
    else {
        panic!("expected CopyCodeBlock action for first block");
    };
    let t0 = Instant::now();
    app.mark_code_block_copied_at(block1, t0);

    let copied1 = render_buffer(&app, width, 18);
    let (copied1_col, _) = find_text_on_row(&copied1, row1, "✓ copied");
    assert!(copied1_col < copy1_col);
    assert_eq!(
        copied1_col + label_width_u16("✓ copied"),
        right_edge,
        "copied label must preserve right-alignment on the header row"
    );
    assert_eq!(
        copied1[(copied1_col, row1)].style().fg,
        app.theme().tool.ok.fg,
        "copied label must use theme success color"
    );
    assert_eq!(
        app.click(left_click(copied1_col, row1)),
        Some(copy_block_action(
            CodeBlockSurface::Transcript,
            1,
            0,
            "first();\n"
        )),
        "hit region must widen to include the left edge of `✓ copied`"
    );
    _ = find_text_on_row(&copied1, row2, "⧉ copy");
    assert_eq!(
        app.markdown_caches().borrow()[1].cached_len(),
        cached_len_before,
        "copied feedback must not thrash MarkdownCache"
    );

    // Clicking the second block updates the active copied target cleanly.
    let Some(AppAction::CopyCodeBlock { block: block2, .. }) =
        app.click(left_click(copy2_col, copy2_row))
    else {
        panic!("expected CopyCodeBlock action for second block");
    };
    let t1 = t0 + Duration::from_millis(500);
    app.mark_code_block_copied_at(block2, t1);

    let copied2 = render_buffer(&app, width, 18);
    _ = find_text_on_row(&copied2, row1, "⧉ copy");
    let (copied2_col, _) = find_text_on_row(&copied2, row2, "✓ copied");
    assert_eq!(
        copied2_col + label_width_u16("✓ copied"),
        right_edge,
        "second block copied label must preserve right-alignment"
    );

    // Before TTL expires, feedback remains visible. At TTL it reverts.
    let before_expiry = t1 + CODE_BLOCK_COPIED_TTL.saturating_sub(Duration::from_millis(1));
    assert!(!app.expire_copied_code_block(before_expiry));
    assert_eq!(app.copied_code_block(), Some(block2));
    assert!(app.expire_copied_code_block(t1 + CODE_BLOCK_COPIED_TTL));
    assert_eq!(app.copied_code_block(), None);

    let reverted = render_buffer(&app, width, 18);
    _ = find_text_on_row(&reverted, row1, "⧉ copy");
    _ = find_text_on_row(&reverted, row2, "⧉ copy");
}

#[test]
fn code_block_copy_feedback_degrades_in_ascii_and_omits_in_narrow_viewport() {
    let ascii_table = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg =
        crate::style::config::resolve_tui_config(None, Some(&ascii_table), &toml::Table::new())
            .expect("resolve ascii config");
    let mut app = test_app().with_tui_config(ascii_cfg);
    app.submit_user_message("two blocks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            ```rust
            first();
            ```

            ```sh
            second
            ```
        "}
        .into(),
    ));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    let block0 = CodeBlockId {
        surface: CodeBlockSurface::Transcript,
        entry_idx: 1,
        block_idx: 0,
    };
    app.mark_code_block_copied_at(block0, Instant::now());

    let ascii_buf = render_buffer(&app, 50, 18);
    let (_, ascii_row1) = find_text(&ascii_buf, "+- rust");
    _ = find_text_on_row(&ascii_buf, ascii_row1, "+ copied");

    // Narrow viewport omits the copy/copied affordance on `+- rust` without leaking onto `+- sh`.
    let narrow_buf = render_buffer(&app, 12, 18);
    let narrow_text = buffer_text(&narrow_buf);
    assert!(
        !narrow_text.contains("copied"),
        "narrow viewport should omit copied button on block 0 without leaking to block 1:\n{narrow_text}"
    );
    let (_, narrow_row1) = find_text(&narrow_buf, "+- rust");
    let narrow_line1: String = (0..narrow_buf.area.width)
        .map(|col| narrow_buf[(col, narrow_row1)].symbol())
        .collect();
    assert!(
        !narrow_line1.contains("copy") && !narrow_line1.contains("copied"),
        "narrow viewport should omit copy button on `+- rust`:\n{narrow_line1}"
    );
}

#[test]
fn copied_code_block_clears_across_surface_reset_rewind_side_chat_and_task_preview_transitions() {
    let mut app = test_app().with_messages(vec![
        Message::user("turn 1"),
        Message::assistant(indoc! {"
            ```rust
            first();
            ```
        "}),
    ]);
    let transcript_block = CodeBlockId {
        surface: CodeBlockSurface::Transcript,
        entry_idx: 1,
        block_idx: 0,
    };
    let side_block = CodeBlockId {
        surface: CodeBlockSurface::SideChat,
        entry_idx: 1,
        block_idx: 0,
    };
    let task_block = CodeBlockId {
        surface: CodeBlockSurface::TaskPreview,
        entry_idx: 0,
        block_idx: 0,
    };

    // Transcript replace & rewind clear Transcript copied state without touching other surfaces.
    app.mark_code_block_copied(transcript_block);
    app.replace_transcript_from_messages(vec![
        Message::user("turn 1"),
        Message::assistant(indoc! {"
            ```rust
            second();
            ```
        "}),
    ]);
    assert_eq!(app.copied_code_block(), None);

    app.mark_code_block_copied(transcript_block);
    assert!(app.apply_rewind(0, false).is_some());
    assert_eq!(app.copied_code_block(), None);

    // Side chat open & close clear SideChat copied state.
    app.mark_code_block_copied(side_block);
    app.open_side_chat(Some("s1".into()), "Audit".into(), Vec::new(), 0);
    assert_eq!(app.copied_code_block(), None);

    app.mark_code_block_copied(side_block);
    app.close_side_chat();
    assert_eq!(app.copied_code_block(), None);

    // Task preview open & close clear TaskPreview copied state.
    app.apply_team_event(spawn_subagent_event(
        "worker",
        "check",
        ox_core::subagent::TeammateState::Running,
    ));
    app.mark_code_block_copied(task_block);
    assert!(app.open_task_preview(0));
    assert_eq!(app.copied_code_block(), None);

    app.mark_code_block_copied(task_block);
    app.close_task_preview();
    assert_eq!(app.copied_code_block(), None);
}

#[test]
fn clicking_session_recap_card_collapses_and_expands_body() {
    let mut app = test_app();
    app.push_recap_card("Verify TTL behavior");

    let click_recap = |app: &mut App| {
        let buf = render_buffer(app, 80, 14);
        let (col, row) = find_text(&buf, "Session recap");
        assert_eq!(app.click(left_click(col, row)), None);
    };
    let body_visible =
        |app: &App| try_find_text(&render_buffer(app, 80, 14), "Verify TTL behavior").is_some();

    assert!(body_visible(&app));
    click_recap(&mut app);
    assert!(!body_visible(&app));

    app.handle_key(ctrl('o'));
    assert!(app.expanded());
    assert!(body_visible(&app));
    click_recap(&mut app);
    assert!(!body_visible(&app));
    click_recap(&mut app);
    assert!(body_visible(&app));
}

#[test]
fn clicking_tool_call_toggles_only_clicked_entry_and_ctrl_o_clears_overrides() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "turn 1", "alpha_tool", "alpha_secret_output");
    push_completed_tool_turn(&mut app, "turn 2", "beta_tool", "beta_secret_output");

    let alpha_idx = tool_entry_idx(app.entries(), "alpha_tool");
    let beta_idx = tool_entry_idx(app.entries(), "beta_tool");

    let initial = render_buffer(&app, 90, 20);
    let initial_text = buffer_text(&initial);
    assert!(!initial_text.contains("alpha_secret_output"));
    assert!(!initial_text.contains("beta_secret_output"));

    let (alpha_col, alpha_row) = find_text(&initial, "alpha_tool");
    assert_eq!(app.click(left_click(alpha_col, alpha_row)), None);
    assert!(!app.expanded());
    assert!(app.is_entry_expanded(alpha_idx));
    assert!(!app.is_entry_expanded(beta_idx));

    let after_click = render_buffer(&app, 90, 20);
    let after_click_text = buffer_text(&after_click);
    assert!(
        after_click_text.contains("alpha_secret_output"),
        "clicked tool call should render expanded output:\n{after_click_text}"
    );
    assert!(
        !after_click_text.contains("beta_secret_output"),
        "sibling tool call must remain collapsed:\n{after_click_text}"
    );

    app.handle_key(ctrl('o'));
    assert!(app.expanded());
    assert!(app.is_entry_expanded(alpha_idx));
    assert!(app.is_entry_expanded(beta_idx));

    let expanded_buf = render_buffer(&app, 90, 22);
    let (beta_col, beta_row) = find_text(&expanded_buf, "beta_tool");
    assert_eq!(app.click(left_click(beta_col, beta_row)), None);
    assert!(app.expanded());
    assert!(app.is_entry_expanded(alpha_idx));
    assert!(!app.is_entry_expanded(beta_idx));

    app.handle_key(ctrl('o'));
    assert!(!app.expanded());
    assert!(!app.is_entry_expanded(alpha_idx));
    assert!(!app.is_entry_expanded(beta_idx));
}

#[test]
fn per_entry_toggle_works_in_side_chat_and_rewind() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "main turn", "main_tool", "main_output");
    app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    for (id, name, out) in [
        ("s1", "side_first", "side_first_body"),
        ("s2", "side_second", "side_second_body"),
    ] {
        app.apply_side_chat_event(AgentEvent::ToolCallStart {
            id: id.into(),
            name: name.into(),
            arguments: json!({}),
            summary: None,
        });
        app.apply_side_chat_event(AgentEvent::ToolResult {
            call_id: id.into(),
            name: name.into(),
            content: out.into(),
            is_error: false,
            display: None,
        });
    }

    let side_entries = &app.side_chat().expect("side").entries;
    let side_first_idx = tool_entry_idx(side_entries, "side_first");
    let side_second_idx = tool_entry_idx(side_entries, "side_second");

    let side_buf = render_buffer(&app, 120, 20);
    let (sf_col, sf_row) = find_text(&side_buf, "side_first");
    assert_eq!(app.click(left_click(sf_col, sf_row)), None);
    let side = app.side_chat().expect("side");
    assert!(side.is_entry_expanded(side_first_idx, app.expanded()));
    assert!(!side.is_entry_expanded(side_second_idx, app.expanded()));
    assert!(!app.expanded());

    let side_after_text = buffer_text(&render_buffer(&app, 120, 20));
    assert!(side_after_text.contains("side_first_body"));
    assert!(!side_after_text.contains("side_second_body"));

    app.handle_key(ctrl('o'));
    let side = app.side_chat().expect("side");
    assert!(app.expanded() && side.expand_overrides().is_empty());
    assert!(side.is_entry_expanded(side_first_idx, app.expanded()));
    assert!(side.is_entry_expanded(side_second_idx, app.expanded()));
    app.close_side_chat();

    app.set_expanded(false);
    push_completed_tool_turn(&mut app, "turn 2", "second_tool", "second_output");
    let main_tool_idx = tool_entry_idx(app.entries(), "main_tool");
    let second_tool_idx = tool_entry_idx(app.entries(), "second_tool");

    app.toggle_entry_expanded(main_tool_idx);
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let rewind_buf = render_buffer(&app, 100, 18);
    let (sec_col, sec_row) = find_text(&rewind_buf, "second_tool");
    assert_eq!(app.click(left_click(sec_col, sec_row)), None);
    let Some(FullscreenMode::Rewind(rewind_state)) = app.fullscreen() else {
        panic!("expected rewind fullscreen mode");
    };
    assert!(
        rewind_state.expand.is_expanded(main_tool_idx)
            && rewind_state.expand.is_expanded(second_tool_idx)
    );
    assert!(
        app.is_entry_expanded(main_tool_idx) && !app.is_entry_expanded(second_tool_idx),
        "rewind clicks must not mutate main transcript expand state"
    );
    assert!(buffer_text(&render_buffer(&app, 100, 18)).contains("second_output"));

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(!app.expanded());
    assert!(app.is_entry_expanded(main_tool_idx) && !app.is_entry_expanded(second_tool_idx));
}

#[test]
fn per_entry_toggle_works_in_task_preview() {
    let mut app = test_app();
    app.apply_team_event(spawn_subagent_event(
        "worker-a",
        "work",
        ox_core::subagent::TeammateState::Running,
    ));
    app.apply_team_event(spawn_subagent_event(
        "worker-b",
        "other",
        ox_core::subagent::TeammateState::Running,
    ));
    for (id, name, out) in [
        ("t1", "task_first", "task_first_body"),
        ("t2", "task_second", "task_second_body"),
    ] {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-a".into(),
            event: AgentEvent::ToolCallStart {
                id: id.into(),
                name: name.into(),
                arguments: json!({}),
                summary: None,
            },
        });
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-a".into(),
            event: AgentEvent::ToolResult {
                call_id: id.into(),
                name: name.into(),
                content: out.into(),
                is_error: false,
                display: None,
            },
        });
    }
    assert!(app.open_task_preview(0));

    let preview_buf = render_buffer(&app, 90, 16);
    let (tf_col, tf_row) = find_text(&preview_buf, "task_first");
    assert_eq!(app.click(left_click(tf_col, tf_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert!(!state.expand.default_expanded());
            assert!(state.expand.is_expanded(0));
            assert!(!state.expand.is_expanded(1));
        }
        other => panic!("expected TaskPreview, got {other:?}"),
    }

    let preview_after_text = buffer_text(&render_buffer(&app, 90, 16));
    assert!(preview_after_text.contains("task_first_body"));
    assert!(!preview_after_text.contains("task_second_body"));

    assert_eq!(app.handle_key(key(KeyCode::Right)), None);
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert!(state.expand.overrides().is_empty());
        }
        other => panic!("expected TaskPreview after switch, got {other:?}"),
    }

    assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    let preview_buf2 = render_buffer(&app, 90, 16);
    let (tf_col, tf_row) = find_text(&preview_buf2, "task_first");
    assert_eq!(app.click(left_click(tf_col, tf_row)), None);
    let (exp_col, exp_row) = find_text(&preview_buf2, "Ctrl+O expand");
    assert_eq!(app.click(left_click(exp_col, exp_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert!(state.expand.default_expanded());
            assert!(state.expand.overrides().is_empty());
            assert!(state.expand.is_expanded(0));
            assert!(state.expand.is_expanded(1));
        }
        other => panic!("expected TaskPreview after footer toggle, got {other:?}"),
    }
}

#[test]
fn task_preview_per_entry_toggle_survives_front_eviction() {
    let mut app = test_app();
    app.apply_team_event(spawn_subagent_event(
        "worker-evict",
        "work",
        ox_core::subagent::TeammateState::Running,
    ));

    // Seed enough entries so adding a few more evicts from the front of the bounded buffer.
    for i in 0..(MAX_TASK_PREVIEW_ENTRIES - 2) {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-evict".into(),
            event: AgentEvent::ToolCallStart {
                id: format!("seed-{i}"),
                name: format!("seed_{i}"),
                arguments: json!({}),
                summary: None,
            },
        });
    }
    for (id, name, out) in [
        ("target", "target_tool", "target_tool_secret_body"),
        ("sibling", "sibling_tool", "sibling_tool_secret_body"),
    ] {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-evict".into(),
            event: AgentEvent::ToolCallStart {
                id: id.into(),
                name: name.into(),
                arguments: json!({}),
                summary: None,
            },
        });
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-evict".into(),
            event: AgentEvent::ToolResult {
                call_id: id.into(),
                name: name.into(),
                content: out.into(),
                is_error: false,
                display: None,
            },
        });
    }

    assert!(app.open_task_preview(0));
    let before = render_buffer(&app, 90, 18);
    let (col, row) = find_text(&before, "target_tool");
    assert_eq!(app.click(left_click(col, row)), None);

    let after_toggle = buffer_text(&render_buffer(&app, 90, 18));
    assert!(after_toggle.contains("target_tool_secret_body"));
    assert!(!after_toggle.contains("sibling_tool_secret_body"));

    // Push additional tool calls to force front-eviction of earlier entries.
    for i in 0..3 {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-evict".into(),
            event: AgentEvent::ToolCallStart {
                id: format!("tail-{i}"),
                name: format!("tail_{i}"),
                arguments: json!({}),
                summary: None,
            },
        });
    }

    let record = &app.background_tasks()[0];
    assert_eq!(record.evicted_entries(), 3);
    let target_abs = record.evicted_entries() + tool_entry_idx(&record.entries, "target_tool");
    let sibling_abs = record.evicted_entries() + tool_entry_idx(&record.entries, "sibling_tool");
    match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert!(state.expand.is_expanded(target_abs));
            assert!(!state.expand.is_expanded(sibling_abs));
        }
        other => panic!("expected TaskPreview after eviction, got {other:?}"),
    }

    let after_eviction = buffer_text(&render_buffer(&app, 90, 24));
    assert!(
        after_eviction.contains("target_tool_secret_body"),
        "toggled entry must stay expanded after front-eviction:\n{after_eviction}"
    );
    assert!(
        !after_eviction.contains("sibling_tool_secret_body"),
        "sibling entry must stay collapsed after front-eviction:\n{after_eviction}"
    );
}

#[test]
fn per_entry_toggle_preserves_index_invariants_across_clear_screen_rewind_and_prompt_rejected() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "turn 1", "tool_one", "output_one");
    push_completed_tool_turn(&mut app, "turn 2", "tool_two", "output_two");
    push_completed_tool_turn(&mut app, "turn 3", "tool_three", "output_three");

    // Hide earlier turns so visible_start > 0.
    app.clear_screen(Some(1));
    assert_eq!(app.hidden_turns(), 2);

    let tool_three_idx = tool_entry_idx(app.entries(), "tool_three");
    let visible_buf = render_buffer(&app, 90, 18);
    let (t3_col, t3_row) = find_text(&visible_buf, "tool_three");
    assert_eq!(app.click(left_click(t3_col, t3_row)), None);
    assert!(app.is_entry_expanded(tool_three_idx));

    let expanded_visible = render_buffer(&app, 90, 18);
    assert!(buffer_text(&expanded_visible).contains("output_three"));

    app.submit_user_message("rejected prompt".into(), Vec::new());
    app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
    let shell_idx_before = app.entries().len() - 1;
    app.toggle_entry_expanded(shell_idx_before);
    assert!(app.is_entry_expanded(shell_idx_before));

    app.apply_agent_event(AgentEvent::PromptRejected {
        reason: "denied".into(),
    });
    let shell_idx_after = shell_idx_before - 1;
    assert!(app.is_entry_expanded(shell_idx_after));
    assert!(!app.is_entry_expanded(shell_idx_before));

    assert!(app.apply_rewind(1, false).is_some());
    assert!(!app.is_entry_expanded(tool_three_idx));
    assert!(!app.is_entry_expanded(shell_idx_after));
}

#[test]
fn rewind_expand_stays_isolated_across_ctrl_o_and_preemption() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "turn 1", "main_tool", "main_output");
    let main_tool_idx = tool_entry_idx(app.entries(), "main_tool");
    app.toggle_entry_expanded(main_tool_idx);

    app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "s1".into(),
        name: "side_tool".into(),
        arguments: json!({}),
        summary: None,
    });
    app.apply_side_chat_event(AgentEvent::ToolResult {
        call_id: "s1".into(),
        name: "side_tool".into(),
        content: "side_output".into(),
        is_error: false,
        display: None,
    });
    let side_tool_idx = tool_entry_idx(&app.side_chat().expect("side chat").entries, "side_tool");
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

    let side_buf = render_buffer(&app, 120, 18);
    let (side_col, side_row) = find_text(&side_buf, "side_tool");
    assert_eq!(app.click(left_click(side_col, side_row)), None);
    assert!(
        app.side_chat()
            .expect("side chat")
            .is_entry_expanded(side_tool_idx, app.expanded())
    );
    app.focus_composer();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(ctrl('o')), None);
    let Some(FullscreenMode::Rewind(rewind_state)) = app.fullscreen() else {
        panic!("expected rewind fullscreen mode");
    };
    assert!(rewind_state.expand.default_expanded());
    assert!(!app.expanded());
    assert!(app.is_entry_expanded(main_tool_idx));
    assert!(
        app.side_chat()
            .expect("side chat")
            .is_entry_expanded(side_tool_idx, app.expanded()),
        "Ctrl+O in rewind mode must not clear side chat overrides"
    );

    let _rx = enqueue_bash_permission(&mut app, "echo preempt");
    assert!(app.fullscreen().is_none());
    assert!(!app.expanded());
    assert!(app.is_entry_expanded(main_tool_idx));
    assert!(
        app.side_chat()
            .expect("side chat")
            .is_entry_expanded(side_tool_idx, app.expanded())
    );
}

#[test]
fn task_preview_resets_on_in_place_replacement_and_prunes_evicted_overrides() {
    let mut app = test_app();
    app.apply_team_event(spawn_subagent_event(
        "worker",
        "initial",
        ox_core::subagent::TeammateState::Running,
    ));
    for (id, name, content) in [
        ("t0", "first_tool", "first_output"),
        ("t1", "second_tool", "second_output"),
    ] {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker".into(),
            event: AgentEvent::ToolCallStart {
                id: id.into(),
                name: name.into(),
                arguments: json!({}),
                summary: None,
            },
        });
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker".into(),
            event: AgentEvent::ToolResult {
                call_id: id.into(),
                name: name.into(),
                content: content.into(),
                is_error: false,
                display: None,
            },
        });
    }
    assert!(app.open_task_preview(0));

    let buf = render_buffer(&app, 100, 18);
    let (col0, row0) = find_text(&buf, "first_tool");
    let (col1, row1) = find_text(&buf, "second_tool");
    assert_eq!(app.click(left_click(col0, row0)), None);
    assert_eq!(app.click(left_click(col1, row1)), None);
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected task preview");
    };
    assert!(state.expand.is_expanded(0) && state.expand.is_expanded(1));

    for i in 2..=MAX_TASK_PREVIEW_ENTRIES {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker".into(),
            event: AgentEvent::Error(format!("entry-{i}")),
        });
    }
    assert_eq!(app.background_tasks()[0].evicted_entries(), 1);
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected task preview after eviction");
    };
    assert!(
        !state.expand.is_expanded(0) && state.expand.is_expanded(1),
        "eviction must prune override 0 while retaining surviving override 1"
    );

    assert_eq!(app.handle_key(ctrl('o')), None);
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker".into(),
        event: AgentEvent::ToolCallStart {
            id: "t-live".into(),
            name: "live_tool".into(),
            arguments: json!({}),
            summary: None,
        },
    });
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker".into(),
        event: AgentEvent::ToolResult {
            call_id: "t-live".into(),
            name: "live_tool".into(),
            content: "live_output".into(),
            is_error: false,
            display: None,
        },
    });
    let live_buf = render_buffer(&app, 100, 18);
    let (live_col, live_row) = find_text(&live_buf, "live_tool");
    assert_eq!(app.click(left_click(live_col, live_row)), None);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.handle_key(key('m')), None);
    assert_eq!(app.handle_key(key('h')), None);
    app.set_task_preview_notice(crate::notices::NoticeSeverity::Info, "transient notice");
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected task preview before replacement");
    };
    assert!(
        !state.expand.overrides().is_empty() && state.scroll.offset() > 0 && state.notice.is_some()
    );

    app.apply_team_event(spawn_subagent_event(
        "worker",
        "restarted",
        ox_core::subagent::TeammateState::Running,
    ));
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected task preview after subagent replacement");
    };
    assert!(!state.expand.default_expanded() && state.expand.overrides().is_empty());
    assert_eq!(state.message_draft, None);
    assert_eq!(state.notice, None);
    assert_eq!(state.scroll.offset(), 0);
}

#[test]
fn task_preview_resets_on_plugin_task_in_place_replacement() {
    let mut app = test_app();
    app.apply_plugin_task_event(PluginTaskEvent::Started {
        plugin_name: "ox-bg".into(),
        params: TaskStartedParams {
            task_id: "job-1".into(),
            kind: "shell".into(),
            label: "build".into(),
            description: Some("first run".into()),
            agent_id: None,
            output_path: None,
            session_id: None,
        },
    });
    assert!(app.open_task_preview(0));
    assert_eq!(app.handle_key(ctrl('o')), None);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    app.set_task_preview_notice(crate::notices::NoticeSeverity::Info, "plugin notice");

    app.apply_plugin_task_event(PluginTaskEvent::Started {
        plugin_name: "ox-bg".into(),
        params: TaskStartedParams {
            task_id: "job-1".into(),
            kind: "shell".into(),
            label: "build".into(),
            description: Some("second run".into()),
            agent_id: None,
            output_path: None,
            session_id: None,
        },
    });
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected task preview after plugin task replacement");
    };
    assert!(state.expand.default_expanded() && state.expand.overrides().is_empty());
    assert_eq!(state.notice, None);
    assert_eq!(state.scroll.offset(), 0);
}

#[test]
fn stale_transcript_toggle_clicks_ignore_out_of_range_indices_on_all_surfaces() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "turn 1", "hidden_tool", "hidden_output");
    push_completed_tool_turn(&mut app, "turn 2", "only_tool", "only_output");
    let hidden_tool_idx = tool_entry_idx(app.entries(), "hidden_tool");
    app.clear_screen(Some(1));
    assert!(app.visible_entries().len() < app.entries().len());
    let out_of_bounds = app.entries().len();

    for stale_idx in [hidden_tool_idx, out_of_bounds] {
        let mut hits = app.hit_map().borrow_mut();
        hits.clear();
        hits.push(
            Rect::new(0, 0, 10, 1),
            HitTarget::TranscriptToggleEntry(stale_idx),
        );
        drop(hits);
        assert_eq!(app.click(left_click(2, 0)), None);
    }
    assert!(app.expand_overrides().is_empty());

    app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    let side_oob = app.side_chat().expect("side chat").entries.len();
    {
        let mut hits = app.hit_map().borrow_mut();
        hits.clear();
        hits.push(Rect::new(0, 0, 10, 1), HitTarget::SideChatPane);
        hits.push(
            Rect::new(0, 0, 10, 1),
            HitTarget::TranscriptToggleEntry(side_oob),
        );
    }
    assert_eq!(app.click(left_click(2, 0)), None);
    assert!(
        app.side_chat()
            .expect("side chat")
            .expand_overrides()
            .is_empty()
    );
    app.close_side_chat();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    {
        let mut hits = app.hit_map().borrow_mut();
        hits.clear();
        hits.push(
            Rect::new(0, 0, 10, 1),
            HitTarget::TranscriptToggleEntry(out_of_bounds),
        );
    }
    assert_eq!(app.click(left_click(2, 0)), None);
    let Some(FullscreenMode::Rewind(rewind_state)) = app.fullscreen() else {
        panic!("expected rewind fullscreen mode");
    };
    assert!(rewind_state.expand.overrides().is_empty());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

    app.apply_team_event(spawn_subagent_event(
        "worker",
        "work",
        ox_core::subagent::TeammateState::Running,
    ));
    for i in 0..=MAX_TASK_PREVIEW_ENTRIES {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker".into(),
            event: AgentEvent::Error(format!("e-{i}")),
        });
    }
    assert!(app.open_task_preview(0));
    let evicted = app.background_tasks()[0].evicted_entries();
    let beyond = evicted + app.background_tasks()[0].entries.len();
    for stale_idx in [evicted - 1, beyond] {
        let mut hits = app.hit_map().borrow_mut();
        hits.clear();
        hits.push(
            Rect::new(0, 0, 10, 1),
            HitTarget::TranscriptToggleEntry(stale_idx),
        );
        drop(hits);
        assert_eq!(app.click(left_click(2, 0)), None);
    }
    let Some(FullscreenMode::TaskPreview(preview_state)) = app.fullscreen() else {
        panic!("expected task preview");
    };
    assert!(preview_state.expand.overrides().is_empty());
}

#[test]
fn entry_viewer_mouse_show_all_scroll_copy_shift_bypass_and_collapse() {
    let lines_25: String = (1..=25)
        .map(|i| format!("entry-row-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut app = test_app();
    push_completed_tool_turn(&mut app, "inspect", "read_big", &lines_25);
    let tool_idx = app
        .entries()
        .iter()
        .position(|e| matches!(e, crate::app::TranscriptEntry::ToolCall { .. }))
        .expect("tool entry");
    app.toggle_entry_expanded(tool_idx);

    let main_buf = render_buffer(&app, 90, 26);
    let (show_col, show_row) = find_text(&main_buf, "[Show all 25 lines]");
    assert_eq!(app.click(left_click(show_col, show_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::EntryViewer(state)) => {
            assert_eq!(state.source, EntryViewerSource::Transcript);
            assert_eq!(state.entry_idx, tool_idx);
        }
        other => panic!("expected EntryViewer from main transcript, got {other:?}"),
    }

    let viewer_buf = render_buffer(&app, 90, 14);
    assert!(buffer_text(&viewer_buf).contains("entry-row-01"));
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    let scrolled_buf = render_buffer(&app, 90, 14);
    assert!(
        !buffer_text(&scrolled_buf).contains("entry-row-01")
            && buffer_text(&scrolled_buf).contains("entry-row-04")
    );
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    let back_buf = render_buffer(&app, 90, 14);
    assert!(buffer_text(&back_buf).contains("entry-row-01"));

    let (copy_col, copy_row) = find_text(&back_buf, "c copy");
    assert_eq!(
        app.click(left_click(copy_col, copy_row)),
        Some(AppAction::CopyToClipboard(lines_25))
    );

    let (close_col, close_row) = find_text(&back_buf, "Esc/q close");
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: close_col,
            row: close_row,
            modifiers: KeyModifiers::SHIFT,
        }),
        None
    );
    assert!(
        matches!(app.fullscreen(), Some(FullscreenMode::EntryViewer(_))),
        "Shift+click must bypass mouse capture"
    );
    assert_eq!(app.click(left_click(close_col, close_row)), None);
    assert!(app.fullscreen().is_none());

    let main_buf2 = render_buffer(&app, 90, 26);
    let (hdr_col, hdr_row) = find_text(&main_buf2, "read_big");
    assert_eq!(app.click(left_click(hdr_col, hdr_row)), None);
    assert!(
        !app.is_entry_expanded(tool_idx),
        "clicking elsewhere on an expanded entry must collapse it"
    );
}

#[test]
fn entry_viewer_opens_via_show_all_from_side_chat_task_preview_and_rewind() {
    let lines_25: String = (1..=25)
        .map(|i| format!("entry-row-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let side_lines_26: String = (1..=26)
        .map(|i| format!("side-row-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut app = test_app();
    push_completed_tool_turn(&mut app, "inspect", "read_big", &lines_25);

    app.open_side_chat(None, "Side".into(), vec![Message::user("m1")], 1);
    app.apply_side_chat_event(AgentEvent::ToolCallStart {
        id: "side_t1".into(),
        name: "side_read".into(),
        arguments: json!({"path": "side.txt"}),
        summary: Some("side.txt".into()),
    });
    app.apply_side_chat_event(AgentEvent::ToolResult {
        call_id: "side_t1".into(),
        name: "side_read".into(),
        content: side_lines_26,
        is_error: false,
        display: None,
    });
    app.set_expanded(true);
    let side_buf = render_buffer(&app, 120, 28);
    let (side_show_col, side_show_row) = find_text(&side_buf, "[Show all 26 lines]");
    assert_eq!(app.click(left_click(side_show_col, side_show_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::EntryViewer(state)) => {
            assert_eq!(state.source, EntryViewerSource::SideChat);
        }
        other => panic!("expected EntryViewer from SideChat, got {other:?}"),
    }
    app.handle_key(key(KeyCode::Esc));
    assert!(app.fullscreen().is_none());
    app.close_side_chat();

    app.apply_team_event(spawn_subagent_event(
        "worker-1",
        "inspecting task",
        ox_core::subagent::TeammateState::Running,
    ));
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker-1".into(),
        event: AgentEvent::ToolCallStart {
            id: "tp1".into(),
            name: "task_read".into(),
            arguments: json!({"path": "task.txt"}),
            summary: Some("task.txt".into()),
        },
    });
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker-1".into(),
        event: AgentEvent::ToolResult {
            call_id: "tp1".into(),
            name: "task_read".into(),
            content: lines_25,
            is_error: false,
            display: None,
        },
    });
    assert!(app.open_task_preview(0));
    let tp_buf = render_buffer(&app, 90, 28);
    let (tp_show_col, tp_show_row) = find_text(&tp_buf, "[Show all 25 lines]");
    assert_eq!(app.click(left_click(tp_show_col, tp_show_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::EntryViewer(state)) => {
            assert_eq!(state.source, EntryViewerSource::TaskPreview);
        }
        other => panic!("expected EntryViewer from TaskPreview, got {other:?}"),
    }
    app.handle_key(key(KeyCode::Esc));
    assert!(
        matches!(app.fullscreen(), Some(FullscreenMode::TaskPreview(_))),
        "Esc must restore wrapped TaskPreview"
    );
    app.close_task_preview();

    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));
    let rw_buf = render_buffer(&app, 90, 28);
    let (rw_show_col, rw_show_row) = find_text(&rw_buf, "[Show all 25 lines]");
    assert_eq!(app.click(left_click(rw_show_col, rw_show_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::EntryViewer(state)) => {
            assert_eq!(state.source, EntryViewerSource::Rewind);
        }
        other => panic!("expected EntryViewer from Rewind, got {other:?}"),
    }
    app.handle_key(key(KeyCode::Esc));
    assert!(
        matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))),
        "Esc must restore wrapped Rewind"
    );
}

#[test]
fn drag_to_select_copies_text_highlights_cells_and_disambiguates_from_click() {
    let mut app = test_app();
    push_completed_tool_turn(&mut app, "inspect output", "read_file", "line 1\nline 2");
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            Hello drag copy world
            Second selectable line"
        }
        .into(),
    ));
    let buf = render_buffer(&app, 90, 20);
    let (start_col, start_row) = find_text(&buf, "drag");
    let (end_col, end_row) = find_text(&buf, "Second");

    // Drag across two transcript rows: highlights during drag and copies on release.
    assert_eq!(app.handle_mouse(left_down(start_col, start_row)), None);
    assert_eq!(
        app.handle_mouse(left_drag(end_col + 5, end_row)),
        None,
        "drag must enter Selecting without emitting an action yet"
    );
    let highlighted = render_buffer(&app, 90, 20);
    assert!(
        highlighted[(start_col, start_row)]
            .modifier
            .contains(Modifier::REVERSED),
        "selected start cell must render with REVERSED modifier"
    );
    let copied = app.handle_mouse(left_up(end_col + 5, end_row));
    assert_eq!(
        copied,
        Some(AppAction::CopyToClipboard("drag copy world\nSecond".into()))
    );

    // Dragging across a toggleable tool call copies text without toggling expansion.
    let (tool_col, tool_row) = find_text(&buf, "read_file");
    assert!(!app.expanded());
    assert_eq!(app.handle_mouse(left_down(tool_col, tool_row)), None);
    assert_eq!(app.handle_mouse(left_drag(tool_col + 8, tool_row)), None);
    assert_eq!(
        app.handle_mouse(left_up(tool_col + 8, tool_row)),
        Some(AppAction::CopyToClipboard("read_file".into()))
    );
    assert!(
        app.expand_overrides().is_empty(),
        "drag across a toggleable tool call must not toggle it"
    );

    // Releasing on a different cell without an intermediate Drag event does not click the button.
    assert_eq!(app.handle_mouse(left_down(tool_col, tool_row)), None);
    assert_eq!(
        app.handle_mouse(left_up(tool_col + 8, tool_row)),
        Some(AppAction::CopyToClipboard("read_file".into()))
    );
    assert!(
        app.expand_overrides().is_empty(),
        "releasing off-anchor without Drag must not toggle the tool call"
    );

    // Dragging across blank lines must not copy bare newlines.
    let blank_row = end_row + 1;
    assert_eq!(app.handle_mouse(left_down(0, blank_row)), None);
    assert_eq!(app.handle_mouse(left_drag(10, blank_row + 1)), None);
    assert_eq!(app.handle_mouse(left_up(10, blank_row + 1)), None);

    // Plain click (Down + Up at same cell) still toggles expansion.
    assert_eq!(app.click(left_click(tool_col, tool_row)), None);
    assert!(
        !app.expand_overrides().is_empty(),
        "plain click on tool call must still toggle it"
    );
}

#[test]
fn drag_to_select_clamps_to_originating_pane_in_split_layout() {
    let mut app = test_app();
    app.apply_agent_event(AgentEvent::TextDelta("left pane alpha".into()));
    app.open_side_chat(None, "Side".into(), vec![Message::user("side msg")], 1);
    app.apply_side_chat_event(AgentEvent::TextDelta("right pane omega".into()));
    let buf = render_buffer(&app, 120, 18);
    let (left_col, left_row) = find_text(&buf, "left pane alpha");
    let (right_col, right_row) = find_text(&buf, "right pane omega");

    assert_eq!(app.handle_mouse(left_down(left_col, left_row)), None);
    assert_eq!(app.handle_mouse(left_drag(right_col + 5, right_row)), None);
    let highlighted = render_buffer(&app, 120, 18);
    assert!(
        highlighted[(left_col, left_row)]
            .modifier
            .contains(Modifier::REVERSED),
        "originating left pane cell must be highlighted"
    );
    assert!(
        !highlighted[(right_col, right_row)]
            .modifier
            .contains(Modifier::REVERSED),
        "neighboring right pane must not highlight when dragging from left pane"
    );

    let Some(AppAction::CopyToClipboard(copied)) =
        app.handle_mouse(left_up(right_col + 5, right_row))
    else {
        panic!("expected CopyToClipboard action");
    };
    assert!(copied.contains("left pane alpha"), "copied={copied:?}");
    assert!(
        !copied.contains("omega") && !copied.contains('│'),
        "selection must exclude pane border and neighboring pane: {copied:?}"
    );
}

#[test]
fn drag_to_select_cancels_on_esc_scroll_right_click_capture_off_shift_and_lifecycle() {
    let mut app = test_app();
    app.open_overlay(Overlay::info("Info", "alpha beta gamma delta", false));
    let buf = render_buffer(&app, 80, 16);
    let (col, row) = find_text(&buf, "alpha");

    // Esc cancels active drag without dismissing the open overlay.
    assert_eq!(app.handle_mouse(left_down(col, row)), None);
    assert_eq!(app.handle_mouse(left_drag(col + 9, row)), None);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(
        matches!(app.overlay(), Some(Overlay::Info { .. })),
        "Esc during active drag must cancel drag without dismissing overlay"
    );
    assert_eq!(
        app.handle_mouse(left_up(col + 9, row)),
        None,
        "releasing mouse after Esc-cancelled drag must not copy"
    );

    // Scroll cancels active drag.
    assert_eq!(app.handle_mouse(left_down(col, row)), None);
    assert_eq!(app.handle_mouse(left_drag(col + 9, row)), None);
    assert_eq!(
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, col, row)),
        None
    );
    assert_eq!(
        app.handle_mouse(left_up(col + 9, row)),
        None,
        "releasing mouse after scroll-cancelled drag must not copy"
    );

    // Right-click cancels active drag.
    assert_eq!(app.handle_mouse(left_down(col, row)), None);
    assert_eq!(app.handle_mouse(left_drag(col + 9, row)), None);
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert_eq!(app.handle_mouse(left_up(col + 9, row)), None);

    // Lifecycle cancellation (Resize / FocusLost) clears active drag.
    assert_eq!(app.handle_mouse(left_down(col, row)), None);
    assert_eq!(app.handle_mouse(left_drag(col + 9, row)), None);
    app.cancel_mouse_gesture();
    assert_eq!(app.handle_mouse(left_up(col + 9, row)), None);

    // Disabling mouse capture cancels active drag.
    assert_eq!(app.handle_mouse(left_down(col, row)), None);
    assert_eq!(app.handle_mouse(left_drag(col + 9, row)), None);
    app.set_mouse_capture(false);
    app.set_mouse_capture(true);
    assert_eq!(app.handle_mouse(left_up(col + 9, row)), None);

    // Shift-modified drag bypasses mouse capture and cancels any active drag.
    assert_eq!(app.handle_mouse(left_down(col, row)), None);
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: col + 9,
            row,
            modifiers: KeyModifiers::SHIFT,
        }),
        None
    );
    assert_eq!(app.handle_mouse(left_up(col + 9, row)), None);
}

#[test]
fn drag_to_select_pauses_transcript_auto_follow_while_streaming() {
    let mut app = test_app();
    let initial: String = (1..=15)
        .map(|i| format!("initial-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.apply_agent_event(AgentEvent::TextDelta(initial));
    let before = render_buffer(&app, 80, 14);
    let (col, row) = find_text(&before, "initial-line-12");

    // Begin drag selection on a visible line.
    assert_eq!(app.handle_mouse(left_down(col, row)), None);
    assert_eq!(app.handle_mouse(left_drag(col + 14, row)), None);

    // Stream additional lines while drag is active.
    let extra = indoc! {"

        streamed-line-16
        streamed-line-17
        streamed-line-18
        streamed-line-19"
    };
    app.apply_agent_event(AgentEvent::TextDelta(extra.into()));
    let during = render_buffer(&app, 80, 14);
    assert_eq!(
        find_text(&during, "initial-line-12"),
        (col, row),
        "visible transcript rows must stay pinned while drag selection is active"
    );

    let copied = app.handle_mouse(left_up(col + 14, row));
    assert_eq!(
        copied,
        Some(AppAction::CopyToClipboard("initial-line-12".into()))
    );
}

#[test]
fn jump_to_bottom_pill_tracks_unread_and_clicks_back_to_bottom_in_main_and_side_chat() {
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

    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);
    let idle_buf = render_buffer(&app, 80, 16);
    assert!(buffer_text(&idle_buf).contains("↓ Back to bottom"));

    app.apply_agent_event(AgentEvent::TextDelta("streaming more".into()));
    let stream_buf = render_buffer(&app, 80, 16);
    assert!(buffer_text(&stream_buf).contains("↓ New output"));

    app.apply_agent_event(AgentEvent::Error("boom".into()));
    let unread_buf = render_buffer(&app, 80, 16);
    let (pill_col, pill_row) = find_text(&unread_buf, "↓ 1 new message");

    app.open_overlay(Overlay::info("Help", "Hidden pill", false));
    let overlay_buf = render_buffer(&app, 80, 16);
    assert!(!buffer_text(&overlay_buf).contains("↓ 1 new message"));
    app.handle_key(key(KeyCode::Esc));

    _ = render_buffer(&app, 80, 16);
    assert_eq!(app.click(left_click(pill_col, pill_row)), None);
    assert_eq!(app.scroll(), 0);
    assert!(!app.scroll_state().has_unread());

    app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    for idx in 0..10 {
        app.push_side_system_message(format!("side line {idx}"));
    }
    app.handle_key(key(KeyCode::PageUp));
    app.apply_side_chat_event(AgentEvent::TextDelta("side stream".into()));
    let side_buf = render_buffer(&app, 120, 16);
    let (side_col, side_row) = find_text(&side_buf, "↓ 1 new message");
    assert_eq!(app.click(left_click(side_col, side_row)), None);
    let side = app.side_chat().expect("side chat");
    assert_eq!(side.scroll.offset(), 0);
    assert!(!side.scroll.has_unread());
}

#[test]
fn clicking_session_mode_badge_cycles_mode_across_border_styles_and_header() {
    for border in [InputBorderStyle::TopBottom, InputBorderStyle::Rounded] {
        let mut cfg = TuiConfig::default();
        cfg.input.border = border;
        let mut app = test_app().with_tui_config(cfg);
        assert_eq!(app.session_mode(), SessionMode::Manual);

        let buf = render_buffer(&app, 80, 14);
        let (badge_col, badge_row) = find_text(&buf, " MANUAL ");
        if border == InputBorderStyle::Rounded {
            let corner_col = buf.area.width - 1;
            assert_eq!(app.click(left_click(corner_col, badge_row)), None);
            assert_eq!(app.session_mode(), SessionMode::Manual);
        }

        assert_eq!(
            app.click(left_click(badge_col + 1, badge_row)),
            Some(AppAction::SetSessionMode(SessionMode::Plan))
        );
        assert_eq!(app.session_mode(), SessionMode::Plan);
    }

    let mut header_cfg = TuiConfig::default();
    header_cfg.input.border = InputBorderStyle::None;
    header_cfg.layout.slots.insert(0, LayoutSlot::Header);
    let mut header_app = test_app().with_tui_config(header_cfg);
    let header_buf = render_buffer(&header_app, 80, 14);
    let (badge_col, badge_row) = find_text(&header_buf, " MANUAL ");
    assert_eq!(
        header_app.click(left_click(badge_col + 1, badge_row)),
        Some(AppAction::SetSessionMode(SessionMode::Plan))
    );
    assert_eq!(header_app.session_mode(), SessionMode::Plan);
}

fn push_completed_tool_turn(app: &mut App, prompt: &str, tool_name: &str, output: &str) {
    app.submit_user_message(prompt.into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: format!("call-{tool_name}"),
        name: tool_name.into(),
        arguments: json!({"path": "src/main.rs"}),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: format!("call-{tool_name}"),
        name: tool_name.into(),
        content: output.into(),
        is_error: false,
        display: None,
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

trait MouseClickExt {
    fn click(&mut self, events: [MouseEvent; 2]) -> Option<AppAction>;
    fn click_at(&mut self, events: [MouseEvent; 2], now: Instant) -> Option<AppAction>;
}

impl MouseClickExt for App {
    fn click(&mut self, events: [MouseEvent; 2]) -> Option<AppAction> {
        let now = self.task_clock_now();
        self.click_at(events, now)
    }

    fn click_at(&mut self, [down, up]: [MouseEvent; 2], now: Instant) -> Option<AppAction> {
        assert_eq!(self.handle_mouse_at(down, now), None);
        self.handle_mouse_at(up, now)
    }
}

fn left_click(col: u16, row: u16) -> [MouseEvent; 2] {
    [
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        },
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        },
    ]
}

fn wheel(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn make_resume_store() -> Arc<Mutex<SessionStore>> {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let beta_messages = (1..=10).flat_map(|i| {
        [
            Message::user(format!("beta preview line {i:02}")),
            Message::assistant(format!("beta reply line {i:02}")),
        ]
    });
    for seed in [
        SessionSeed::new("s-first")
            .title("Alpha Session")
            .working_dir("/work/proj-a")
            .message(Message::user("first preview prompt")),
        SessionSeed::new("s-second")
            .title("Beta Session")
            .working_dir("/work/proj-a")
            .messages(beta_messages),
        SessionSeed::new("s-third")
            .title("Gamma Session")
            .working_dir("/work/proj-a")
            .message(Message::user("gamma preview prompt")),
        SessionSeed::new("s-other")
            .title("Other Project")
            .working_dir("/work/proj-b")
            .message(Message::user("other project prompt")),
    ] {
        _ = seed.seed_into(&store);
    }
    Arc::new(Mutex::new(store))
}

fn open_resume_app(store: Arc<Mutex<SessionStore>>) -> App {
    let mut app = test_app()
        .with_cwd("/work/proj-a")
        .with_session_id("s-third")
        .with_session_store(store);
    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Resume(_))));
    app
}

fn resume_state(app: &App) -> &ResumeState {
    match app.fullscreen() {
        Some(FullscreenMode::Resume(state)) => state,
        _ => panic!("expected resume fullscreen"),
    }
}

fn make_rewind_app() -> App {
    let mut app = test_app();
    for i in 1..=4 {
        app.submit_user_message(format!("user turn {i}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(formatdoc! {"
            reply {i} line a
            reply {i} line b
            reply {i} line c"
        }));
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
        indoc! {"
            thought line 1
            thought line 2"
        }
        .into(),
    ));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t-rewind".into(),
        name: "search_code".into(),
        arguments: json!({"query": "hit_map"}),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "t-rewind".into(),
        name: "search_code".into(),
        content: indoc! {"
            match 1
            match 2"
        }
        .into(),
        is_error: false,
        display: None,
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

fn tool_entry_idx(entries: &[TranscriptEntry], target: &str) -> usize {
    entries
        .iter()
        .position(|e| matches!(e, TranscriptEntry::ToolCall { name, .. } if name == target))
        .unwrap_or_else(|| panic!("expected `{target}` tool call entry"))
}

fn copy_block_action(
    surface: CodeBlockSurface,
    entry_idx: usize,
    block_idx: usize,
    text: &str,
) -> AppAction {
    AppAction::CopyCodeBlock {
        block: CodeBlockId {
            surface,
            entry_idx,
            block_idx,
        },
        text: text.into(),
    }
}

fn compaction_summary_message(summary_md: &str) -> Message {
    Message::user(formatdoc! {"
        {SUMMARY_OPEN_TAG}
        {summary_md}
        {SUMMARY_CLOSE_TAG}"
    })
    .with_compaction(ox_core::compaction::CompactionMetadata {
        summary: summary_md.to_owned(),
        ..ox_core::compaction::CompactionMetadata::default()
    })
}

fn find_text_on_row(buf: &Buffer, row: u16, needle: &str) -> (u16, u16) {
    let line: String = (0..buf.area.width)
        .map(|col| buf[(col, row)].symbol())
        .collect();
    if let Some(byte_idx) = line.find(needle) {
        let col = line[..byte_idx].chars().count();
        return (u16::try_from(col).unwrap_or(u16::MAX), row);
    }
    panic!("text `{needle}` not found on row {row}:\n{line}");
}

fn label_width_u16(label: &str) -> u16 {
    u16::try_from(label.chars().count()).expect("label width fits in u16")
}

fn left_down(col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn left_drag(col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn left_up(col: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}
