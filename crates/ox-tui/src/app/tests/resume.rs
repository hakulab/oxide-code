use crossterm::event::KeyCode;
use ox_core::message::Message;
use ox_core::session::{ForkPoint, SessionArchiveFilter, SessionStore};
use ox_core::test_support::{SessionSeed, TEST_MODEL};

use super::super::{App, AppAction, ResumePreviewTarget, ResumeRow, ResumeState, TranscriptEntry};
use super::{ctrl, key, test_app, test_app_with_sessions, type_text};

fn resume_state(app: &App) -> &ResumeState {
    app.resume().expect("expected open resume picker")
}

fn open_resume_picker(app: &mut App) {
    type_text(app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
}

#[test]
fn resume_command_with_id_switches_directly_without_fullscreen() {
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-cur").working_dir("/repo/ox"),
        SessionSeed::new("s-peer").working_dir("/repo/ox"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-cur");

    type_text(&mut app, "/resume s-peer");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchSession("s-peer".into()))
    );
    assert!(!app.is_resume_picker_open());
    assert!(app.resume().is_none());
}

#[test]
fn resume_picker_scopes_to_cwd_and_toggles_all_projects_with_tab() {
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-cur").working_dir("/repo/ox"),
        SessionSeed::new("s-peer").working_dir("/repo/ox"),
        SessionSeed::new("s-other").working_dir("/repo/other"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-cur");

    open_resume_picker(&mut app);
    let state = resume_state(&app);
    assert!(!state.all_projects);
    assert_eq!(state.filtered_sessions().len(), 2);

    app.handle_key(key(KeyCode::Tab));
    let state = resume_state(&app);
    assert!(state.all_projects);
    assert_eq!(state.filtered_sessions().len(), 3);
}

#[test]
fn resume_picker_filters_by_query_and_clears_query_before_closing_on_esc() {
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-cur")
            .title("Current Auth Fix")
            .working_dir("/repo/ox"),
        SessionSeed::new("s-other")
            .title("Other Repo")
            .working_dir("/repo/other"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-cur");

    open_resume_picker(&mut app);
    app.handle_key(key(KeyCode::Tab));
    type_text(&mut app, "other");
    let filtered = resume_state(&app).filtered_sessions();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "s-other");

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(resume_state(&app).query, "");
    assert!(app.is_resume_picker_open());

    app.handle_key(key(KeyCode::Esc));
    assert!(!app.is_resume_picker_open());
}

#[test]
fn resume_picker_renames_selected_session_in_store() {
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-cur").working_dir("/repo/ox"),
        SessionSeed::new("s-other")
            .title("Other Repo")
            .working_dir("/repo/other"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-cur");

    open_resume_picker(&mut app);
    app.handle_key(key(KeyCode::Tab));
    type_text(&mut app, "other");

    app.handle_key(ctrl('r'));
    app.handle_key(key('!'));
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
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-cur").working_dir("/repo/ox"),
        SessionSeed::new("s-other")
            .title("Other Repo")
            .working_dir("/repo/other"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-cur");

    open_resume_picker(&mut app);
    app.handle_key(key(KeyCode::Tab));
    type_text(&mut app, "other");

    app.handle_key(ctrl('d'));
    app.handle_key(key('y'));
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
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-cur").working_dir("/repo/ox"),
        SessionSeed::new("s-peer").working_dir("/repo/ox"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-cur");

    open_resume_picker(&mut app);
    type_text(&mut app, "s-cur");
    app.handle_key(ctrl('d'));
    let state = resume_state(&app);
    assert!(state.confirm_delete.is_none());
    assert!(state.notice.as_ref().is_some_and(|n| {
        n.severity == crate::notices::NoticeSeverity::Warn && n.message.contains("active")
    }));
}

#[test]
fn resume_picker_reports_missing_session_store() {
    let mut app = test_app();
    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(!app.is_resume_picker_open());
    assert!(app.resume().is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("no session store configured")
    ));
}

#[test]
fn resume_picker_is_blocked_while_busy() {
    let mut app = test_app();
    app.submit_user_message("working".into(), Vec::new());
    let entry_count = app.entries().len();
    app.open_resume_picker(Vec::new());
    assert!(!app.is_resume_picker_open());
    assert!(app.resume().is_none());
    assert_eq!(app.entries().len(), entry_count);
    let notice = app
        .notices()
        .primary()
        .expect("busy /resume should emit a notice");
    assert_eq!(notice.severity, crate::notices::NoticeSeverity::Warn);
    assert!(notice.message.contains("busy"));
    app.open_resume_from_store();
    assert!(!app.is_resume_picker_open());
    assert!(app.resume().is_none());
}

#[test]
fn resume_picker_loads_multiline_preview_entries_for_selected_session() {
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-1").working_dir("/repo/ox"),
        SessionSeed::new("s-7").working_dir("/repo/ox").messages([
            Message::user("line one\nline two"),
            Message::assistant("reply one\nreply two"),
        ]),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-1");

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
fn resume_preview_keeps_a_quoted_summary_as_a_prompt_when_the_real_summary_is_out_of_view() {
    let quote = "<compaction-summary>quoted text</compaction-summary>";
    let messages = [
        Message::user("old question"),
        Message::assistant("old reply"),
    ]
    .into_iter()
    .chain((0..6).flat_map(|_| [Message::user(quote), Message::assistant("reply")]));
    let (mut app, store) = test_app_with_sessions([SessionSeed::new("s-comp")
        .working_dir("/repo/ox")
        .messages(messages)]);
    store
        .lock()
        .unwrap()
        .record_compaction("s-comp", 1, quote, "manual")
        .unwrap();
    app = app.with_cwd("/repo/ox").with_session_id("s-comp");

    open_resume_picker(&mut app);

    assert_eq!(
        resume_state(&app).preview_entries.first(),
        Some(&TranscriptEntry::User(quote.into()))
    );
}

#[test]
fn resume_picker_navigates_with_arrows_paging_and_toggles_preview() {
    let (mut app, _store) = test_app_with_sessions((1..=7).map(|idx| {
        SessionSeed::new(format!("s-{idx}"))
            .title(format!("Session {idx}"))
            .working_dir("/repo/ox")
    }));
    app = app.with_cwd("/repo/ox").with_session_id("s-1");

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
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-1")
            .title("Session 1")
            .working_dir("/repo/ox"),
        SessionSeed::new("s-7")
            .title("Session 7")
            .working_dir("/repo/ox"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-1");

    open_resume_picker(&mut app);
    type_text(&mut app, "s-7");

    app.handle_key(ctrl('r'));
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Esc));
    let state = resume_state(&app);
    assert!(state.renaming.is_none());

    let orig_title = state
        .selected_session()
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
            .selected_session()
            .expect("selected session")
            .title,
        orig_title
    );
}

#[test]
fn resume_picker_cancels_delete_confirmation_on_n_and_esc() {
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-1").working_dir("/repo/ox"),
        SessionSeed::new("s-7").working_dir("/repo/ox"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-1");

    open_resume_picker(&mut app);
    type_text(&mut app, "s-7");

    app.handle_key(ctrl('d'));
    assert_eq!(resume_state(&app).confirm_delete.as_deref(), Some("s-7"));
    app.handle_key(key('n'));
    assert!(resume_state(&app).confirm_delete.is_none());

    app.handle_key(key(KeyCode::Delete));
    assert_eq!(resume_state(&app).confirm_delete.as_deref(), Some("s-7"));
    app.handle_key(key(KeyCode::Esc));
    assert!(resume_state(&app).confirm_delete.is_none());
}

#[test]
fn resume_picker_backspace_edits_query_and_ctrl_f_forks_selected_session() {
    let (mut app, _store) = test_app_with_sessions([
        SessionSeed::new("s-1").working_dir("/repo/ox"),
        SessionSeed::new("s-7").working_dir("/repo/ox"),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-1");

    open_resume_picker(&mut app);
    type_text(&mut app, "s-7");

    app.handle_key(key(KeyCode::Backspace));
    let state = resume_state(&app);
    assert_eq!(state.query, "s-");

    let expected_id = state
        .selected_session()
        .expect("selected session")
        .id
        .clone();
    assert_eq!(
        app.handle_key(ctrl('f')),
        Some(AppAction::ForkSession {
            session_id: expected_id,
            at: ForkPoint::Head,
            title: None,
        })
    );
    assert!(!app.is_resume_picker_open());
    assert!(app.resume().is_none());
}

#[test]
fn resume_picker_page_navigation_uses_list_page_size() {
    let (mut app, _store) = test_app_with_sessions((1..=15).map(|idx| {
        SessionSeed::new(format!("s-{idx:02}"))
            .title(format!("Session {idx}"))
            .working_dir("/repo/ox")
    }));
    app = app.with_cwd("/repo/ox");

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

#[test]
fn resume_picker_tree_expands_active_ancestors_folds_and_promotes_on_parent_delete() {
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-root-a")
            .title("Root A")
            .working_dir("/repo/ox"),
        SessionSeed::new("s-root-b")
            .title("Root B")
            .working_dir("/repo/ox"),
    ]);
    {
        let guard = store.lock().unwrap();
        guard
            .create_child_session("s-child-a", "Child A", TEST_MODEL, "/repo/ox", "s-root-a")
            .unwrap();
        guard
            .create_child_session(
                "s-grandchild-a",
                "Grandchild A",
                TEST_MODEL,
                "/repo/ox",
                "s-child-a",
            )
            .unwrap();
        guard
            .create_child_session("s-child-b", "Child B", TEST_MODEL, "/repo/ox", "s-root-b")
            .unwrap();
    }
    app = app.with_cwd("/repo/ox").with_session_id("s-grandchild-a");

    open_resume_picker(&mut app);

    let state = resume_state(&app);
    assert!(state.expanded_sessions.contains("s-root-a"));
    assert!(state.expanded_sessions.contains("s-child-a"));
    assert!(!state.expanded_sessions.contains("s-root-b"));

    let ids: Vec<&str> = state
        .filtered_sessions()
        .into_iter()
        .map(|s| s.id.as_str())
        .collect();
    assert!(ids.contains(&"s-grandchild-a"));
    assert!(!ids.contains(&"s-child-b"));

    let root_b_idx = ids.iter().position(|&id| id == "s-root-b").unwrap();
    for _ in 0..root_b_idx {
        app.handle_key(key(KeyCode::Down));
    }
    assert_eq!(
        resume_state(&app).selected_session().unwrap().id,
        "s-root-b"
    );

    app.handle_key(key(KeyCode::Right));
    assert!(resume_state(&app).expanded_sessions.contains("s-root-b"));
    assert_eq!(
        resume_state(&app).selected_session().unwrap().id,
        "s-root-b"
    );

    app.handle_key(key(KeyCode::Right));
    assert_eq!(
        resume_state(&app).selected_session().unwrap().id,
        "s-child-b"
    );

    app.handle_key(key(KeyCode::Left));
    assert_eq!(
        resume_state(&app).selected_session().unwrap().id,
        "s-root-b"
    );

    app.handle_key(key(KeyCode::Left));
    assert!(!resume_state(&app).expanded_sessions.contains("s-root-b"));

    app.handle_key(ctrl('d'));
    app.handle_key(key('y'));

    let state = resume_state(&app);
    let promoted = state
        .sessions
        .iter()
        .find(|s| s.id == "s-child-b")
        .expect("child-b promoted to root");
    assert_eq!(promoted.parent_session_id, None);
    assert!(!state.expanded_sessions.contains("s-root-b"));
}

#[test]
fn resume_picker_search_includes_dimmed_ancestors_without_mutating_fold_state() {
    let (mut app, store) = test_app_with_sessions([SessionSeed::new("s-parent")
        .title("Auth Refactor")
        .working_dir("/repo/ox")
        .messages([Message::user("early"), Message::assistant("reply")])]);
    {
        let guard = store.lock().unwrap();
        guard
            .record_compaction("s-parent", 1, "Summary of early", "manual")
            .unwrap();
        guard
            .create_child_session(
                "s-child-match",
                "OAuth Token Fix",
                TEST_MODEL,
                "/repo/ox",
                "s-parent",
            )
            .unwrap();
    }
    app = app.with_cwd("/repo/ox").with_session_id("s-parent");

    open_resume_picker(&mut app);
    assert!(resume_state(&app).expanded_sessions.is_empty());

    type_text(&mut app, "oauth");
    let state = resume_state(&app);
    assert!(state.expanded_sessions.is_empty());

    let rows = state.visible_rows();
    assert_eq!(rows.len(), 2);
    assert!(matches!(
        &rows[0],
        ResumeRow::Session {
            summary,
            is_search_context: true,
            ..
        } if summary.id == "s-parent"
    ));
    assert!(matches!(
        &rows[1],
        ResumeRow::Session {
            summary,
            is_search_context: false,
            ..
        } if summary.id == "s-child-match"
    ));
}

#[test]
fn resume_picker_expands_archived_epochs_and_forks_on_enter_and_ctrl_f() {
    let (mut app, store) = test_app_with_sessions([SessionSeed::new("s-comp")
        .title("Compacted Session")
        .working_dir("/repo/ox")
        .messages([
            Message::user("epoch 1 question"),
            Message::assistant("epoch 1 answer"),
            Message::user("current question"),
            Message::assistant("current answer"),
        ])]);
    store
        .lock()
        .unwrap()
        .record_compaction("s-comp", 1, "Compacted epoch 1 summary", "manual")
        .unwrap();
    app = app.with_cwd("/repo/ox").with_session_id("s-comp");

    open_resume_picker(&mut app);
    assert!(resume_state(&app).cached_epochs.is_empty());

    app.handle_key(key(KeyCode::Right));
    let state = resume_state(&app);
    assert!(state.expanded_sessions.contains("s-comp"));
    assert!(state.cached_epochs.contains_key("s-comp"));

    let rows = state.visible_rows();
    assert_eq!(rows.len(), 2);
    assert!(matches!(
        &rows[1],
        ResumeRow::Epoch { epoch, .. } if epoch.epoch_index == 1 && !epoch.is_current
    ));

    app.handle_key(key(KeyCode::Right));
    let state = resume_state(&app);
    assert_eq!(state.selected, 1);
    assert_eq!(
        state.preview_target,
        Some(ResumePreviewTarget::Epoch {
            session_id: "s-comp".into(),
            epoch_index: 1,
        })
    );
    assert_eq!(
        state.preview_entries,
        vec![
            TranscriptEntry::User("epoch 1 question".into()),
            TranscriptEntry::Assistant("epoch 1 answer".into()),
        ]
    );

    app.handle_key(ctrl('r'));
    assert!(resume_state(&app).renaming.is_none());
    app.handle_key(ctrl('d'));
    assert!(resume_state(&app).confirm_delete.is_none());

    app.handle_key(key(KeyCode::Left));
    assert_eq!(resume_state(&app).selected, 0);

    app.handle_key(key(KeyCode::Right));
    assert_eq!(resume_state(&app).selected, 1);
    let expected_fork = AppAction::ForkSession {
        session_id: "s-comp".into(),
        at: ForkPoint::BeforeCompaction(1),
        title: Some("Compacted Session (epoch 1)".into()),
    };
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(expected_fork.clone())
    );
    assert!(!app.is_resume_picker_open());
    assert!(app.resume().is_none());

    open_resume_picker(&mut app);
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.handle_key(ctrl('f')), Some(expected_fork));
    assert!(!app.is_resume_picker_open());
    assert!(app.resume().is_none());
}

#[test]
fn resume_picker_persists_cursor_in_search_query_and_rename_draft() {
    let (mut app, store) = test_app_with_sessions([SessionSeed::new("s-1")
        .title("Alpha")
        .working_dir("/repo/ox")]);
    app = app.with_cwd("/repo/ox").with_session_id("s-1");

    open_resume_picker(&mut app);

    type_text(&mut app, "ac");
    app.handle_key(ctrl('b'));
    app.handle_key(key('b'));
    assert_eq!(resume_state(&app).query, "abc");
    assert_eq!(resume_state(&app).query_cursor, 2);
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(resume_state(&app).query, "ac");
    assert_eq!(resume_state(&app).query_cursor, 1);

    app.handle_key(key(KeyCode::Esc));
    assert_eq!(resume_state(&app).query, "");
    assert_eq!(resume_state(&app).query_cursor, 0);

    app.handle_key(ctrl('r'));
    assert_eq!(resume_state(&app).rename_cursor, "Alpha".len());
    app.handle_key(key(KeyCode::Left));
    app.handle_key(key(KeyCode::Left));
    app.handle_key(key(KeyCode::Delete));
    app.handle_key(key('P'));
    assert_eq!(
        resume_state(&app)
            .renaming
            .as_ref()
            .map(|(_, d)| d.as_str()),
        Some("AlpPa")
    );
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(resume_state(&app).rename_cursor, 0);
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session("s-1")
            .unwrap()
            .unwrap()
            .title,
        "AlpPa"
    );
}

#[test]
fn resume_picker_archives_unarchives_and_cycles_archive_filter() {
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-old")
            .title("Old session")
            .working_dir("/repo/ox"),
        SessionSeed::new("s-active")
            .title("Current session")
            .working_dir("/repo/ox")
            .messages([Message::user("latest")]),
    ]);
    app = app.with_cwd("/repo/ox").with_session_id("s-active");

    let visible_ids = |app: &App| -> Vec<String> {
        resume_state(app)
            .filtered_sessions()
            .into_iter()
            .map(|s| s.id.clone())
            .collect()
    };
    let is_archived = |id: &str| -> bool {
        store
            .lock()
            .unwrap()
            .get_session(id)
            .unwrap()
            .unwrap()
            .archived_at
            .is_some()
    };

    open_resume_picker(&mut app);
    assert_eq!(
        resume_state(&app).archive_filter,
        SessionArchiveFilter::Active
    );
    assert_eq!(visible_ids(&app), vec!["s-active", "s-old"]);

    app.handle_key(ctrl('a'));
    assert_eq!(
        resume_state(&app).notice,
        Some(crate::app::LocalNotice::new(
            crate::notices::NoticeSeverity::Warn,
            "Cannot archive the active session.",
        ))
    );
    assert!(!is_archived("s-active"));

    app.handle_key(key(KeyCode::Down));
    app.handle_key(ctrl('a'));
    assert!(is_archived("s-old"));
    assert_eq!(visible_ids(&app), vec!["s-active"]);

    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(
        resume_state(&app).archive_filter,
        SessionArchiveFilter::Archived
    );
    assert_eq!(visible_ids(&app), vec!["s-old"]);

    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(resume_state(&app).archive_filter, SessionArchiveFilter::All);
    assert_eq!(visible_ids(&app), vec!["s-active", "s-old"]);

    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(
        resume_state(&app).archive_filter,
        SessionArchiveFilter::Active
    );
    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(
        resume_state(&app).archive_filter,
        SessionArchiveFilter::Archived
    );

    app.handle_key(ctrl('a'));
    assert!(!is_archived("s-old"));
    assert_eq!(visible_ids(&app), Vec::<String>::new());
}

#[test]
fn resume_picker_enforces_inherited_archive_guards_and_refreshes_recent_on_close() {
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-parent")
            .title("Parent Session")
            .working_dir("/repo/ox"),
        SessionSeed::new("s-other")
            .title("Other Root")
            .working_dir("/repo/ox"),
    ]);
    {
        let guard = store.lock().unwrap();
        guard
            .create_child_session(
                "s-child",
                "Child Session",
                TEST_MODEL,
                "/repo/ox",
                "s-parent",
            )
            .unwrap();
        guard.set_updated_at("s-parent", 1_000).unwrap();
        guard.set_updated_at("s-child", 2_000).unwrap();
        guard.set_updated_at("s-other", 3_000).unwrap();
    }
    app = app.with_cwd("/repo/ox").with_session_id("s-child");

    // Archiving an ancestor of the active session is blocked.
    open_resume_picker(&mut app);
    type_text(&mut app, "s-parent");
    app.handle_key(ctrl('a'));
    assert_eq!(
        resume_state(&app).notice,
        Some(crate::app::LocalNotice::new(
            crate::notices::NoticeSeverity::Warn,
            "Cannot archive an ancestor of the active session.",
        ))
    );
    assert!(
        store
            .lock()
            .unwrap()
            .get_session("s-parent")
            .unwrap()
            .unwrap()
            .archived_at
            .is_none()
    );

    // Switch active session to s-other so s-parent can be archived.
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Esc));
    app = app.with_session_id("s-other");

    open_resume_picker(&mut app);
    type_text(&mut app, "s-parent");
    app.handle_key(ctrl('a'));

    // Clear query and switch to Archived filter: both parent and child are archived, and
    // unarchiving the child while its parent is archived warns without mutating state.
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::BackTab));
    type_text(&mut app, "s-child");
    let archived_rows = resume_state(&app).visible_rows();
    assert!(archived_rows.iter().all(|row| matches!(
        row,
        ResumeRow::Session {
            is_archived: true,
            ..
        }
    )));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(ctrl('a'));
    assert_eq!(
        resume_state(&app).notice,
        Some(crate::app::LocalNotice::new(
            crate::notices::NoticeSeverity::Warn,
            crate::app::ARCHIVED_ANCESTOR_UNARCHIVE_WARN,
        ))
    );

    // Closing /resume refreshes recent_sessions so archived s-parent is removed.
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.recent_sessions(), []);

    // /unarchive on a session whose ancestor is archived emits a warning notice.
    app = app.with_session_id("s-child");
    type_text(&mut app, "/unarchive");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let notice = app
        .notices()
        .primary()
        .expect("expected archived-ancestor warning");
    assert_eq!(notice.severity, crate::notices::NoticeSeverity::Warn);
    assert_eq!(notice.message, crate::app::ARCHIVED_ANCESTOR_UNARCHIVE_WARN);
}

#[test]
fn recent_sessions_excludes_child_and_fork_sessions_so_roots_are_not_crowded_out() {
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("root-1")
            .title("Root 1")
            .working_dir("/repo/ox"),
        SessionSeed::new("root-2")
            .title("Root 2")
            .working_dir("/repo/ox"),
        SessionSeed::new("root-3")
            .title("Root 3")
            .working_dir("/repo/ox"),
    ]);
    {
        let guard = store.lock().unwrap();
        guard.set_updated_at("root-1", 1_000).unwrap();
        guard.set_updated_at("root-2", 2_000).unwrap();
        guard.set_updated_at("root-3", 3_000).unwrap();
        for idx in 1..=5 {
            let child_id = format!("child-{idx}");
            guard
                .create_child_session(&child_id, &child_id, TEST_MODEL, "/repo/ox", "root-1")
                .unwrap();
            guard.set_updated_at(&child_id, 10_000 + idx * 100).unwrap();
        }
    }
    app = app.with_cwd("/repo/ox");

    let recent_ids: Vec<&str> = app
        .recent_sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(recent_ids, vec!["root-3", "root-2", "root-1"]);
}

#[test]
fn resume_cwd_filter_matches_normalized_and_legacy_raw_working_dirs() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let real_proj = dir.path().join("real-proj");
    let link_proj = dir.path().join("link-proj");
    let other_proj = dir.path().join("other-proj");
    std::fs::create_dir(&real_proj).expect("create real proj");
    std::fs::create_dir(&other_proj).expect("create other proj");
    std::os::unix::fs::symlink(&real_proj, &link_proj).expect("create symlink");

    let real_str = SessionStore::normalize_working_dir(real_proj.to_str().expect("utf8 path"));
    let other_str = SessionStore::normalize_working_dir(other_proj.to_str().expect("utf8 path"));
    let link_with_slash = format!("{}/", link_proj.display());
    assert_ne!(link_with_slash, real_str);

    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-real")
            .title("Canonical project")
            .working_dir(&real_str),
        SessionSeed::new("s-other")
            .title("Other project")
            .working_dir(&other_str),
    ]);
    app = app.with_cwd(&link_with_slash);

    open_resume_picker(&mut app);

    let visible_ids: Vec<&str> = resume_state(&app)
        .filtered_sessions()
        .into_iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(
        visible_ids,
        vec!["s-real"],
        "symlinked cwd with trailing slash must match canonicalized session working_dir"
    );

    // Also verify legacy non-canonical `working_dir` rows match the raw cwd branch directly.
    let mut summaries = store
        .lock()
        .expect("lock store")
        .list_session_summaries(SessionArchiveFilter::All)
        .expect("list summaries");
    let mut legacy = summaries
        .iter()
        .find(|s| s.id == "s-real")
        .expect("canonical summary")
        .clone();
    legacy.id = "s-legacy".into();
    legacy.title = "Legacy raw cwd".into();
    legacy.working_dir.clone_from(&link_with_slash);
    summaries.push(legacy);

    let state = ResumeState::new(summaries, Some(&link_with_slash));
    let mut matched_ids: Vec<&str> = state
        .filtered_sessions()
        .into_iter()
        .map(|s| s.id.as_str())
        .collect();
    matched_ids.sort_unstable();
    assert_eq!(
        matched_ids,
        vec!["s-legacy", "s-real"],
        "ResumeState must match both legacy raw and canonicalized working_dir rows"
    );
}
