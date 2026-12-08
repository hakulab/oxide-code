use crossterm::event::KeyCode;

use super::super::{App, AppAction, FullscreenMode, ResumeState, TranscriptEntry};
use super::{ctrl, key, type_text};
use crate::test_support::seeded_resume_app;

const SAMPLE_SESSIONS: &[(&str, &str, &str, &str)] = &[
    ("s-cur", "Current Auth Fix", "claude-sonnet", "/repo/ox"),
    ("s-other", "Other Repo", "gemini-flash", "/repo/other"),
    ("s-peer", "TUI Polish", "claude-sonnet", "/repo/ox"),
];

fn resume_state(app: &App) -> &ResumeState {
    match app.fullscreen() {
        Some(FullscreenMode::Resume(state)) => state,
        _ => panic!("expected FullscreenMode::Resume"),
    }
}

fn open_resume_picker(app: &mut App) {
    type_text(app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
}

#[test]
fn resume_command_with_id_switches_directly_without_fullscreen() {
    let (mut app, _store) = seeded_resume_app("/repo/ox", Some("s-cur"), SAMPLE_SESSIONS);

    type_text(&mut app, "/resume s-peer");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchSession("s-peer".into()))
    );
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_scopes_to_cwd_and_toggles_all_projects_with_tab() {
    let (mut app, _store) = seeded_resume_app("/repo/ox", Some("s-cur"), SAMPLE_SESSIONS);

    open_resume_picker(&mut app);
    let state = resume_state(&app);
    assert!(!state.all_projects);
    assert_eq!(state.filtered_sessions(app.cwd()).len(), 2);

    app.handle_key(key(KeyCode::Tab));
    let state = resume_state(&app);
    assert!(state.all_projects);
    assert_eq!(state.filtered_sessions(app.cwd()).len(), 3);
}

#[test]
fn resume_picker_filters_by_query_and_clears_query_before_closing_on_esc() {
    let (mut app, _store) = seeded_resume_app("/repo/ox", Some("s-cur"), SAMPLE_SESSIONS);

    open_resume_picker(&mut app);
    app.handle_key(key(KeyCode::Tab));
    type_text(&mut app, "other");
    let filtered = resume_state(&app).filtered_sessions(app.cwd());
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "s-other");

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(resume_state(&app).query, "");
    assert!(app.fullscreen().is_some());

    app.handle_key(key(KeyCode::Esc));
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_renames_selected_session_in_store() {
    let (mut app, store) = seeded_resume_app("/repo/ox", Some("s-cur"), SAMPLE_SESSIONS);

    open_resume_picker(&mut app);
    app.handle_key(key(KeyCode::Tab));
    type_text(&mut app, "other");

    app.handle_key(ctrl('r'));
    app.handle_key(key(KeyCode::Char('!')));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session("s-other")
            .unwrap()
            .unwrap()
            .title,
        "Other Repo!"
    );
}

#[test]
fn resume_picker_deletes_non_active_session_after_confirmation() {
    let (mut app, store) = seeded_resume_app("/repo/ox", Some("s-cur"), SAMPLE_SESSIONS);

    open_resume_picker(&mut app);
    app.handle_key(key(KeyCode::Tab));
    type_text(&mut app, "other");

    app.handle_key(ctrl('d'));
    app.handle_key(key(KeyCode::Char('y')));
    assert!(
        store
            .lock()
            .unwrap()
            .get_session("s-other")
            .unwrap()
            .is_none()
    );
}

#[test]
fn resume_picker_blocks_deleting_active_session() {
    let (mut app, _store) = seeded_resume_app("/repo/ox", Some("s-cur"), SAMPLE_SESSIONS);

    open_resume_picker(&mut app);
    type_text(&mut app, "s-cur");
    app.handle_key(ctrl('d'));
    let state = resume_state(&app);
    assert!(state.confirm_delete.is_none());
    assert!(
        state
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("active"))
    );
}

#[test]
fn resume_picker_reports_missing_session_store() {
    let mut app = App::new("claude-sonnet");
    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.fullscreen().is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("no session store configured")
    ));
}

#[test]
fn resume_picker_is_blocked_while_busy() {
    let mut app = App::new("claude-sonnet");
    app.submit_user_message("working".into(), Vec::new());
    app.open_resume_picker(Vec::new());
    assert!(app.fullscreen().is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("busy")
    ));
    app.open_resume_from_store();
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_loads_multiline_preview_entries_for_selected_session() {
    let (mut app, store) = seeded_resume_app(
        "/repo/ox",
        Some("s-1"),
        &[
            ("s-1", "Session 1", "claude-sonnet", "/repo/ox"),
            ("s-7", "Session 7", "claude-sonnet", "/repo/ox"),
        ],
    );
    {
        let guard = store.lock().unwrap();
        guard
            .append_message(
                "s-7",
                &ox_core::message::Message::user("line one\nline two"),
            )
            .unwrap();
        guard
            .append_message(
                "s-7",
                &ox_core::message::Message::assistant("reply one\nreply two"),
            )
            .unwrap();
    }

    open_resume_picker(&mut app);
    type_text(&mut app, "s-7");
    let state = resume_state(&app);
    assert_eq!(
        state.preview_entries,
        vec![
            TranscriptEntry::User("line one\nline two".into()),
            TranscriptEntry::Assistant("reply one\nreply two".into()),
        ]
    );
}

#[test]
fn resume_picker_navigates_with_arrows_paging_and_toggles_preview() {
    let sessions: Vec<(String, String)> = (1..=7)
        .map(|idx| (format!("s-{idx}"), format!("Session {idx}")))
        .collect();
    let specs: Vec<(&str, &str, &str, &str)> = sessions
        .iter()
        .map(|(id, title)| (id.as_str(), title.as_str(), "claude-sonnet", "/repo/ox"))
        .collect();
    let (mut app, _store) = seeded_resume_app("/repo/ox", Some("s-1"), &specs);

    open_resume_picker(&mut app);

    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(resume_state(&app).selected, 5);

    app.handle_key(key(KeyCode::Down));
    assert_eq!(resume_state(&app).selected, 6);

    app.handle_key(key(KeyCode::Up));
    assert_eq!(resume_state(&app).selected, 5);

    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(resume_state(&app).selected, 0);

    app.handle_key(ctrl('e'));
    assert!(resume_state(&app).show_preview);
    app.handle_key(ctrl('e'));
    assert!(!resume_state(&app).show_preview);
}

#[test]
fn resume_picker_cancels_rename_on_esc_and_ignores_empty_title() {
    let (mut app, _store) = seeded_resume_app(
        "/repo/ox",
        Some("s-1"),
        &[
            ("s-1", "Session 1", "claude-sonnet", "/repo/ox"),
            ("s-7", "Session 7", "claude-sonnet", "/repo/ox"),
        ],
    );

    open_resume_picker(&mut app);
    type_text(&mut app, "s-7");

    app.handle_key(ctrl('r'));
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Esc));
    let state = resume_state(&app);
    assert!(state.renaming.is_none());

    let orig_title = state
        .selected_session(app.cwd())
        .expect("selected session")
        .title
        .clone();
    app.handle_key(ctrl('r'));
    for _ in 0..orig_title.len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        resume_state(&app)
            .selected_session(app.cwd())
            .expect("selected session")
            .title,
        orig_title
    );
}

#[test]
fn resume_picker_cancels_delete_confirmation_on_n_and_esc() {
    let (mut app, _store) = seeded_resume_app(
        "/repo/ox",
        Some("s-1"),
        &[
            ("s-1", "Session 1", "claude-sonnet", "/repo/ox"),
            ("s-7", "Session 7", "claude-sonnet", "/repo/ox"),
        ],
    );

    open_resume_picker(&mut app);
    type_text(&mut app, "s-7");

    app.handle_key(ctrl('d'));
    assert_eq!(resume_state(&app).confirm_delete.as_deref(), Some("s-7"));
    app.handle_key(key(KeyCode::Char('n')));
    assert!(resume_state(&app).confirm_delete.is_none());

    app.handle_key(key(KeyCode::Delete));
    assert_eq!(resume_state(&app).confirm_delete.as_deref(), Some("s-7"));
    app.handle_key(key(KeyCode::Esc));
    assert!(resume_state(&app).confirm_delete.is_none());
}

#[test]
fn resume_picker_backspace_edits_query_and_ctrl_f_forks_selected_session() {
    let (mut app, _store) = seeded_resume_app(
        "/repo/ox",
        Some("s-1"),
        &[
            ("s-1", "Session 1", "claude-sonnet", "/repo/ox"),
            ("s-7", "Session 7", "claude-sonnet", "/repo/ox"),
        ],
    );

    open_resume_picker(&mut app);
    type_text(&mut app, "s-7");

    app.handle_key(key(KeyCode::Backspace));
    let state = resume_state(&app);
    assert_eq!(state.query, "s-");

    let expected_id = state
        .selected_session(app.cwd())
        .expect("selected session")
        .id
        .clone();
    assert_eq!(
        app.handle_key(ctrl('f')),
        Some(AppAction::ForkSession(expected_id))
    );
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_page_navigation_uses_list_page_size() {
    let sessions: Vec<(String, String)> = (1..=15)
        .map(|idx| (format!("s-{idx:02}"), format!("Session {idx}")))
        .collect();
    let specs: Vec<(&str, &str, &str, &str)> = sessions
        .iter()
        .map(|(id, title)| (id.as_str(), title.as_str(), "claude-sonnet", "/repo/ox"))
        .collect();
    let (mut app, _store) = seeded_resume_app("/repo/ox", None, &specs);

    open_resume_picker(&mut app);

    let state = resume_state(&app);
    assert_eq!(state.list_page_size.get(), 5);

    state.list_page_size.set(8);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(resume_state(&app).selected, 8);

    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(resume_state(&app).selected, 0);

    resume_state(&app).list_page_size.set(0);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(resume_state(&app).selected, 1);
}
