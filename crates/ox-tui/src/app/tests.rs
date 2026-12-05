use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::App;

mod commands;
mod events;
mod input;
mod overlays;
mod resume;
mod rewind;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}
