use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::session::SessionStore;
use ratatui::buffer::Buffer;
use ratatui::text::Line;

use crate::app::App;

pub(crate) fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub(crate) fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}

pub(crate) fn seeded_resume_app(
    cwd: &str,
    active_session_id: Option<&str>,
    sessions: &[(&str, &str, &str, &str)],
) -> (App, Arc<Mutex<SessionStore>>) {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().expect("lock session store");
        for &(id, title, model, session_cwd) in sessions {
            guard
                .create_session(id, title, model, session_cwd)
                .expect("create seeded session");
        }
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd(cwd)
        .with_session_store(Arc::clone(&store));
    if let Some(id) = active_session_id {
        app = app.with_session_id(id);
    }

    (app, store)
}

pub(crate) fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

pub(crate) fn row_text(buf: &Buffer, row: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, row)].symbol())
        .collect()
}

pub(crate) fn buffer_text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}
