use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr as _;

use ox_core::config::TuiConfigPatch;

use super::{key, render_buffer, render_to_string, row_text, type_text};
use crate::app::App;
use crate::style::config::{TuiConfig, load_builtin_tui_preset, resolve_tui_config};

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

    let rendered = render_to_string(&app, 104, 16);
    assert!(rendered.contains("first prompt"));
    assert!(rendered.contains("second prompt"));
    assert!(rendered.contains("Rewind [turn 2/2]"));
    assert!(rendered.contains("↑/↓ turn"));
    assert!(rendered.contains("Shift+↑/↓ scroll"));
    assert!(rendered.contains("Enter rewind"));
    assert!(rendered.contains("f fork"));
    assert!(rendered.contains("Esc cancel"));
    assert!(!rendered.contains("gemini-4-hydrogen"));

    app.handle_key(key(KeyCode::Up));
    let rendered_prev = render_to_string(&app, 104, 16);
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

    // Wide terminal (>= 100 cols): shows both list and preview side by side with transcript
    // formatting, dot separators, and horizontal dividers.
    let wide = render_to_string(&app, 110, 16);
    assert!(wide.contains("[Current Folder]"));
    assert!(wide.contains("Refactor TUI"));
    assert!(wide.contains("[current]"));
    assert!(wide.contains("preview hello"));
    assert!(wide.contains("preview reply"));
    assert!(!wide.contains("You: "));
    assert!(!wide.contains("Assistant: "));
    assert!(!wide.contains('`'));
    assert!(wide.contains("Enter resume"));
    assert!(wide.contains(" · "));
    assert!(wide.contains('┬'));
    assert!(wide.contains('┴'));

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

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    // Wide layout with ASCII border, untitled session, fork badge, and shortened path.
    let wide = render_to_string(&app, 110, 16);
    assert!(wide.contains("(untitled)"));
    assert!(wide.contains("[fork]"));
    assert!(wide.contains("1 msg"));
    assert!(wide.contains("…/c/ox"));
    assert!(wide.contains(" | "));
    assert!(wide.contains("---+---"));

    // Filter to s-empty so it is deterministically selected for empty-preview, rename, and delete.
    type_text(&mut app, "s-empty");
    let wide_empty = render_to_string(&app, 110, 16);
    assert!(wide_empty.contains("No messages in this session yet."));

    // Narrow preview-only mode on the empty session.
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    let narrow_empty_preview = render_to_string(&app, 80, 16);
    assert!(narrow_empty_preview.contains("Empty Session"));
    assert!(narrow_empty_preview.contains("No messages in this session yet."));
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));

    // Rename footer (ASCII preset uses `|` separator).
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    let rename_screen = render_to_string(&app, 100, 16);
    assert!(rename_screen.contains("Rename: Empty Session_"));
    assert!(rename_screen.contains("(Enter save | Esc cancel)"));
    app.handle_key(key(KeyCode::Esc));

    // Delete-confirm footer (on non-active session).
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let delete_screen = render_to_string(&app, 100, 16);
    assert!(delete_screen.contains("Delete session s-empty? [y/N]"));
    app.handle_key(key(KeyCode::Esc));

    // Clear query, then filter to s-active for the notice footer.
    app.handle_key(key(KeyCode::Esc));
    type_text(&mut app, "s-active");
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let notice_screen = render_to_string(&app, 100, 16);
    assert!(notice_screen.contains("Cannot delete the active session."));

    // Empty filtered list in both narrow and wide layouts.
    type_text(&mut app, "zzz-no-match");
    let empty_wide = render_to_string(&app, 110, 16);
    assert!(empty_wide.contains("No matching sessions."));
    assert!(empty_wide.contains("Press Tab to search all projects."));
    assert!(empty_wide.contains("No session selected."));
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
    let short_page = match app.fullscreen() {
        Some(crate::app::FullscreenMode::Resume(state)) => state.list_page_size.get(),
        _ => panic!("expected FullscreenMode::Resume"),
    };
    assert_eq!(short_page, 2);

    app.handle_key(key(KeyCode::PageDown));
    let selected_after_short = match app.fullscreen() {
        Some(crate::app::FullscreenMode::Resume(state)) => state.selected,
        _ => panic!("expected FullscreenMode::Resume"),
    };
    assert_eq!(selected_after_short, 2);

    _ = render_to_string(&app, 100, 20);
    let tall_page = match app.fullscreen() {
        Some(crate::app::FullscreenMode::Resume(state)) => state.list_page_size.get(),
        _ => panic!("expected FullscreenMode::Resume"),
    };
    assert_eq!(tall_page, 8);

    app.handle_key(key(KeyCode::PageDown));
    let selected_after_tall = match app.fullscreen() {
        Some(crate::app::FullscreenMode::Resume(state)) => state.selected,
        _ => panic!("expected FullscreenMode::Resume"),
    };
    assert_eq!(selected_after_tall, 10);

    app.handle_key(key(KeyCode::PageUp));
    let selected_after_up = match app.fullscreen() {
        Some(crate::app::FullscreenMode::Resume(state)) => state.selected,
        _ => panic!("expected FullscreenMode::Resume"),
    };
    assert_eq!(selected_after_up, 2);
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
    let rendered_5 = render_to_string(&app, 110, 5);
    assert!(rendered_5.contains('┬'), "height=5:\n{rendered_5}");
    assert!(rendered_5.contains('┴'), "height=5:\n{rendered_5}");
    assert!(
        rendered_5.contains("Short Viewport"),
        "height=5:\n{rendered_5}"
    );
}
