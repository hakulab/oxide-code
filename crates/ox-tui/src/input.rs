//! Input handling: slash commands, keymaps, overlays, and text editing.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub(crate) mod command;
pub(crate) mod keymap;
pub(crate) mod overlay;
pub(crate) mod paste;
pub(crate) mod text_input;
pub(crate) mod trigger;

/// Returns the character for a plain printable key press (allowing `Shift`, excluding `Ctrl`,
/// `Alt`, and `Super`).
pub(crate) fn plain_char(key: KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            Some(ch)
        }
        _ => None,
    }
}

/// Returns `true` when every character of `needle` appears in `haystack` in order.
pub(crate) fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|target| chars.any(|ch| ch == target))
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::plain_char;

    #[test]
    fn plain_char_filters_chords_and_non_char_keys() {
        let cases = [
            ("none", KeyCode::Char('a'), KeyModifiers::NONE, Some('a')),
            ("shift", KeyCode::Char('A'), KeyModifiers::SHIFT, Some('A')),
            ("control", KeyCode::Char('a'), KeyModifiers::CONTROL, None),
            ("alt", KeyCode::Char('a'), KeyModifiers::ALT, None),
            ("super", KeyCode::Char('a'), KeyModifiers::SUPER, None),
            (
                "ctrl+shift",
                KeyCode::Char('A'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                None,
            ),
            (
                "alt+super",
                KeyCode::Char('a'),
                KeyModifiers::ALT | KeyModifiers::SUPER,
                None,
            ),
            ("enter", KeyCode::Enter, KeyModifiers::NONE, None),
            ("backspace", KeyCode::Backspace, KeyModifiers::NONE, None),
        ];

        for (name, code, modifiers, expected) in cases {
            assert_eq!(
                plain_char(KeyEvent::new(code, modifiers)),
                expected,
                "case `{name}`"
            );
        }
    }
}
