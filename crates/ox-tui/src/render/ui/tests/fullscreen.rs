use crossterm::event::KeyCode;
use insta::assert_snapshot;
use unicode_width::UnicodeWidthStr as _;

use super::{
    ctrl, key, render_buffer, render_snapshot, render_snapshot_matrix, render_to_string, row_text,
    type_text,
};
use crate::app::{App, FullscreenMode, ResumeState};
use crate::style::config::{
    TuiConfig, TuiConfigPatch, load_builtin_tui_preset, resolve_tui_config,
};

fn resume_state(app: &App) -> &ResumeState {
    match app.fullscreen() {
        Some(FullscreenMode::Resume(state)) => state,
        _ => panic!("expected FullscreenMode::Resume"),
    }
}

#[test]
fn render_fullscreen_rewind_shows_transcript_and_footer() {
    let mut app = App::new("gemini-4-hydrogen").with_messages(vec![
        ox_core::message::Message::user("first prompt"),
        ox_core::message::Message::assistant("first answer"),
        ox_core::message::Message::user("second prompt"),
        ox_core::message::Message::assistant("second answer"),
    ]);

    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));

    let turn_2 = render_snapshot(&app, 104, 16);

    app.handle_key(key(KeyCode::Up));
    let turn_1 = render_snapshot(&app, 104, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("turn_2", turn_2),
        ("turn_1", turn_1),
    ]));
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
                &ox_core::message::Message::assistant("preview `reply`"),
            )
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/work/ox")
        .with_session_id("session-1")
        .with_session_store(store);

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    // Wide terminal (>= 100 cols): shows both list and preview side by side.
    let wide_split = render_snapshot(&app, 110, 16);

    // Narrow terminal (< 100 cols): list-only until Ctrl+E toggles preview.
    let narrow_list = render_snapshot(&app, 80, 16);

    app.handle_key(ctrl('e'));
    let narrow_preview = render_snapshot(&app, 80, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("wide_split", wide_split),
        ("narrow_list", narrow_list),
        ("narrow_preview", narrow_preview),
    ]));
}

#[test]
fn render_fullscreen_resume_footers_empty_list_and_preview_states() {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let fork_id = {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-empty", "Empty Session", "claude-sonnet", "/a/b/c/ox")
            .unwrap();
        guard
            .create_session("s-active", "", "claude-sonnet", "/a/b/c/ox")
            .unwrap();
        guard
            .append_message("s-active", &ox_core::message::Message::user("only one"))
            .unwrap();
        guard.fork_session("s-active", None).unwrap()
    };

    let mut ascii_cfg = TuiConfig::default();
    let ascii_patch = load_builtin_tui_preset("ascii").expect("ascii preset");
    ascii_cfg.apply(&ascii_patch);

    let mut app = App::new("claude-sonnet")
        .with_tui_config(ascii_cfg)
        .with_cwd("/a/b/c/ox")
        .with_session_id("s-active")
        .with_session_store(store);

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    let mut sections = Vec::new();

    // Wide layout with ASCII border, untitled session, fork badge, and shortened path.
    sections.push((
        "wide",
        render_snapshot(&app, 110, 16).replace(&fork_id, "<fork-id>"),
    ));

    // Filter to s-empty so it is deterministically selected for empty-preview, rename, and delete.
    type_text(&mut app, "s-empty");
    sections.push(("empty_preview_wide", render_snapshot(&app, 110, 16)));

    // Narrow preview-only mode on the empty session.
    app.handle_key(ctrl('e'));
    sections.push(("empty_preview_narrow", render_snapshot(&app, 80, 16)));
    app.handle_key(ctrl('e'));

    // Rename footer (ASCII preset uses `|` separator).
    app.handle_key(ctrl('r'));
    sections.push(("rename_footer", render_snapshot(&app, 100, 16)));
    app.handle_key(key(KeyCode::Esc));

    // Delete-confirm footer (on non-active session).
    app.handle_key(ctrl('d'));
    sections.push(("delete_footer", render_snapshot(&app, 100, 16)));
    app.handle_key(key(KeyCode::Esc));

    // Clear query, then filter to s-active for the notice footer.
    app.handle_key(key(KeyCode::Esc));
    type_text(&mut app, "s-active");
    app.handle_key(ctrl('d'));
    sections.push(("active_delete_notice", render_snapshot(&app, 100, 16)));

    // Empty filtered list in wide layout.
    type_text(&mut app, "zzz-no-match");
    sections.push(("empty_filtered", render_snapshot(&app, 110, 16)));

    assert_snapshot!(render_snapshot_matrix(sections));
    assert_ne!(fork_id, "");
}

#[test]
fn render_fullscreen_resume_updates_list_page_size_for_page_navigation() {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        for idx in 1..=20 {
            guard
                .create_session(
                    &format!("s-{idx:02}"),
                    &format!("Session {idx}"),
                    "claude-sonnet",
                    "/work/ox",
                )
                .unwrap();
        }
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/work/ox")
        .with_session_store(store);

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    _ = render_to_string(&app, 100, 8);
    assert_eq!(resume_state(&app).list_page_size.get(), 2);

    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(resume_state(&app).selected, 2);

    _ = render_to_string(&app, 100, 20);
    assert_eq!(resume_state(&app).list_page_size.get(), 8);

    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(resume_state(&app).selected, 10);

    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(resume_state(&app).selected, 2);
}

#[test]
fn render_fullscreen_resume_aligns_search_query_with_session_rows_across_presets() {
    for (preset, expected_prefix) in [("default", "⌕  "), ("nerd", "\u{f002}  "), ("ascii", "? ")]
    {
        let store = std::sync::Arc::new(std::sync::Mutex::new(
            ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("s-first", "First Session", "claude-sonnet", "/work/ox")
                .expect("create first session");
            guard
                .create_session("s-second", "Second Session", "claude-sonnet", "/work/ox")
                .expect("create second session");
        }

        let patch = load_builtin_tui_preset(preset).expect("built-in preset");
        let cfg = resolve_tui_config(None, Some(&patch), &TuiConfigPatch::default());
        let mut app = App::new("claude-sonnet")
            .with_cwd("/work/ox")
            .with_tui_config(cfg)
            .with_session_store(store);

        type_text(&mut app, "/resume");
        app.handle_key(key(KeyCode::Enter));

        let buf = render_buffer(&app, 110, 14);
        let search_row = row_text(&buf, 0);
        assert!(
            search_row.contains(&format!("{expected_prefix}Search sessions")),
            "{preset}: expected {expected_prefix:?} before placeholder in `{search_row}`"
        );
        let title_row = row_text(&buf, 2);
        let meta_row = row_text(&buf, 3);

        let query_col = search_row[..search_row.find("Search sessions").expect("search")].width();
        let title_col = title_row[..title_row
            .find("First Session")
            .or_else(|| title_row.find("Second Session"))
            .expect("session title")]
            .width();
        let meta_col = meta_row[..meta_row.find("just now").expect("session metadata")].width();

        assert_eq!(
            query_col, title_col,
            "{preset}: search query col ({query_col}) should match session title col ({title_col})\n{search_row}\n{title_row}"
        );
        assert_eq!(
            query_col, meta_col,
            "{preset}: search query col ({query_col}) should match metadata col ({meta_col})\n{search_row}\n{meta_row}"
        );
    }
}

#[test]
fn render_fullscreen_resume_omits_dividers_on_short_terminals() {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-short", "Short Viewport", "claude-sonnet", "/work/ox")
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/work/ox")
        .with_session_store(store);

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    // Heights 1..=4 leave content_area.height < 4, so horizontal dividers are omitted without panicking.
    for height in 1..=4 {
        let rendered = render_to_string(&app, 110, height);
        assert!(
            !rendered.contains('─') && !rendered.contains('┬') && !rendered.contains('┴'),
            "height={height}: expected dividers omitted:\n{rendered}"
        );
    }

    // Height 5 gives content_area.height == 4, restoring both top and bottom dividers.
    assert_snapshot!(render_snapshot(&app, 110, 5));
}
