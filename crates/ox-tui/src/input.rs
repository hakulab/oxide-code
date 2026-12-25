//! Input handling: slash commands, keymaps, overlays, and text editing.

pub(crate) mod command;
pub(crate) mod dismiss;
pub(crate) mod history;
pub(crate) mod inspector;
pub(crate) mod keymap;
pub(crate) mod overlay;
pub(crate) mod paste;
pub(crate) mod text_input;
pub(crate) mod tokens;
pub(crate) mod trigger;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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

pub(crate) fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|target| chars.any(|ch| ch == target))
}

/// Splits POSIX-style shell-quoted words, returning `None` on an unterminated quote.
pub(crate) fn split_shell_words(input: &str) -> Option<Vec<String>> {
    enum Quote {
        Single,
        Double,
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<Quote> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(Quote::Single) => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(Quote::Double) => match ch {
                '"' => quote = None,
                '\\' => {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\')
                    {
                        _ = chars.next();
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                }
                _ => current.push(ch),
            },
            None => match ch {
                '\'' => {
                    quote = Some(Quote::Single);
                    in_token = true;
                }
                '"' => {
                    quote = Some(Quote::Double);
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
        }
    }

    if quote.is_some() {
        return None;
    }
    if in_token {
        tokens.push(current);
    }
    Some(tokens)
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
