use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::test_support::{key, type_text};

mod commands;
mod events;
mod input;
mod overlays;
mod resume;
mod rewind;

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}
