use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::super::{App, AppAction, FullscreenMode, TranscriptEntry};
use super::{key, type_text};

#[test]
fn resume_picker_filter_scope_navigation_rename_delete_and_esc_precedence() {
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-cur", "Current Auth Fix", "claude-sonnet", "/repo/ox")
            .unwrap();
        guard
            .append_message("s-cur", &ox_core::message::Message::user("fix auth"))
            .unwrap();
        guard
            .create_session("s-other", "Other Repo", "gemini-flash", "/repo/other")
            .unwrap();
        guard
            .create_session("s-peer", "TUI Polish", "claude-sonnet", "/repo/ox")
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/repo/ox")
        .with_session_id("s-cur")
        .with_session_store(Arc::clone(&store));

    // /resume <id> switches directly without opening fullscreen.
    type_text(&mut app, "/resume s-peer");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchSession("s-peer".into()))
    );
    assert!(app.fullscreen().is_none());

    // /resume opens fullscreen picker scoped to current folder (2 sessions).
    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(!state.all_projects);
    assert_eq!(state.filtered_sessions(app.cwd()).len(), 2);

    // Tab toggles to All Projects (3 sessions).
    app.handle_key(key(KeyCode::Tab));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.all_projects);
    assert_eq!(state.filtered_sessions(app.cwd()).len(), 3);

    // Type query "other" -> filters to s-other.
    type_text(&mut app, "other");
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    let filtered = state.filtered_sessions(app.cwd());
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "s-other");

    // Ctrl+R inline rename -> append "!" and Enter commits to store.
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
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

    // Ctrl+D on non-active session opens inline confirmation; 'y' deletes it.
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('y')));
    assert!(
        store
            .lock()
            .unwrap()
            .get_session("s-other")
            .unwrap()
            .is_none()
    );

    // Esc clears non-empty query first, then closes fullscreen on second Esc.
    app.handle_key(key(KeyCode::Esc));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume after clearing query");
    };
    assert_eq!(state.query, "");

    // Ctrl+D on active session is blocked with a notice.
    type_text(&mut app, "s-cur");
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.confirm_delete.is_none());
    assert!(
        state
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("active"))
    );

    // Clear query, then Esc closes fullscreen.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_guards_missing_store_and_busy_state() {
    // Without a session store, /resume reports unavailable.
    let mut no_store_app = App::new("claude-sonnet");
    type_text(&mut no_store_app, "/resume");
    assert_eq!(no_store_app.handle_key(key(KeyCode::Enter)), None);
    assert!(no_store_app.fullscreen().is_none());
    assert!(matches!(
        no_store_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("no session store configured")
    ));

    // While busy, both /resume and open_resume_picker are blocked.
    let mut busy_app = App::new("claude-sonnet");
    busy_app.submit_user_message("working".into(), Vec::new());
    busy_app.open_resume_picker(Vec::new());
    assert!(busy_app.fullscreen().is_none());
    assert!(matches!(
        busy_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("busy")
    ));
    busy_app.open_resume_from_store();
    assert!(busy_app.fullscreen().is_none());
}

#[test]
fn resume_picker_paging_preview_fork_and_cancel_paths() {
    // Populate 7 sessions in-memory, including multi-line messages for preview formatting.
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        for idx in 1..=7 {
            let id = format!("s-{idx}");
            let title = format!("Session {idx}");
            guard
                .create_session(&id, &title, "claude-sonnet", "/repo/ox")
                .unwrap();
        }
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

    let mut app = App::new("claude-sonnet")
        .with_cwd("/repo/ox")
        .with_session_id("s-1")
        .with_session_store(Arc::clone(&store));

    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    // Filter to s-7 so preview deterministically loads its multi-line messages.
    type_text(&mut app, "s-7");
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.preview_lines.iter().any(|l| l == "You: line one"));
    assert!(state.preview_lines.iter().any(|l| l == "  line two"));
    assert!(
        state
            .preview_lines
            .iter()
            .any(|l| l == "Assistant: reply one")
    );
    assert!(state.preview_lines.iter().any(|l| l == "  reply two"));

    // Clear query to restore all 7 sessions before paging.
    app.handle_key(key(KeyCode::Esc));

    // PageDown / PageUp / Down / Up navigation.
    app.handle_key(key(KeyCode::PageDown));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 5);

    app.handle_key(key(KeyCode::Down));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 6);

    app.handle_key(key(KeyCode::Up));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 5);

    app.handle_key(key(KeyCode::PageUp));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 0);

    // Ctrl+E toggles show_preview on and off.
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.show_preview);
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(!state.show_preview);
}

#[test]
fn resume_picker_rename_delete_cancel_and_fork() {
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-1", "Session 1", "claude-sonnet", "/repo/ox")
            .unwrap();
        guard
            .create_session("s-7", "Session 7", "claude-sonnet", "/repo/ox")
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/repo/ox")
        .with_session_id("s-1")
        .with_session_store(Arc::clone(&store));

    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut app, "s-7");

    // Ctrl+R rename cancel (Esc) and empty-title no-op (Backspace all + Enter).
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Esc));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.renaming.is_none());

    let orig_title = state
        .selected_session(app.cwd())
        .expect("selected session")
        .title
        .clone();
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    for _ in 0..orig_title.len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    app.handle_key(key(KeyCode::Enter));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(
        state
            .selected_session(app.cwd())
            .expect("selected session")
            .title,
        orig_title
    );

    // Ctrl+D delete cancel via 'n' and via Esc.
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('n')));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.confirm_delete.is_none());

    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Esc));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.confirm_delete.is_none());

    // Backspace removes the last character of the active query ("s-7" -> "s-").
    app.handle_key(key(KeyCode::Backspace));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.query, "s-");

    // Ctrl+F emits ForkSession and exits fullscreen.
    let expected_id = state
        .selected_session(app.cwd())
        .expect("selected session")
        .id
        .clone();
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        Some(AppAction::ForkSession(expected_id))
    );
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_page_navigation_uses_list_page_size() {
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        for idx in 1..=15 {
            guard
                .create_session(
                    &format!("s-{idx:02}"),
                    &format!("Session {idx}"),
                    "claude-sonnet",
                    "/repo/ox",
                )
                .unwrap();
        }
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/repo/ox")
        .with_session_store(store);

    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.list_page_size.get(), 5);

    state.list_page_size.set(8);
    app.handle_key(key(KeyCode::PageDown));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 8);

    app.handle_key(key(KeyCode::PageUp));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 0);

    state.list_page_size.set(0);
    app.handle_key(key(KeyCode::PageDown));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 1);
}
