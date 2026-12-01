//! Non-blocking inline overlay primitives rendered between the transcript and input box.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Interactive overlay primitive shown above the input box without obscuring the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// Filterable single-choice list.
    Select {
        /// Heading shown in the overlay border.
        title: String,
        /// Candidate items.
        items: Vec<String>,
        /// Index into the currently filtered items.
        selected: usize,
        /// Case-insensitive substring filter typed by the user.
        filter: String,
    },
    /// Binary yes/no confirmation prompt.
    Confirm {
        /// Heading shown in the overlay border.
        title: String,
        /// Prompt message displayed inside the overlay.
        message: String,
        /// Currently highlighted choice (`true` = Yes, `false` = No).
        selected: bool,
    },
    /// Single-line text input prompt.
    Input {
        /// Heading shown in the overlay border.
        title: String,
        /// Current text value.
        value: String,
        /// Cursor byte offset within `value`.
        cursor: usize,
    },
}

/// Result produced when an [`Overlay`] completes or is dismissed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayOutcome {
    /// User chose an item from [`Overlay::Select`].
    Selected(String),
    /// User answered [`Overlay::Confirm`].
    Confirmed(bool),
    /// User submitted text from [`Overlay::Input`].
    Submitted(String),
    /// User dismissed the overlay with `Esc`.
    Dismissed,
}

impl Overlay {
    /// Creates a new [`Overlay::Select`] with no initial filter.
    pub fn select(title: impl Into<String>, items: Vec<String>) -> Self {
        Self::Select {
            title: title.into(),
            items,
            selected: 0,
            filter: String::new(),
        }
    }

    /// Creates a new [`Overlay::Confirm`] defaulting to `Yes`.
    pub fn confirm(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Confirm {
            title: title.into(),
            message: message.into(),
            selected: true,
        }
    }

    /// Creates a new [`Overlay::Input`] with an empty buffer.
    pub fn input(title: impl Into<String>) -> Self {
        Self::Input {
            title: title.into(),
            value: String::new(),
            cursor: 0,
        }
    }

    /// Returns the filtered items for [`Overlay::Select`], or an empty slice for other variants.
    pub fn filtered_items(&self) -> Vec<&str> {
        let Self::Select { items, filter, .. } = self else {
            return Vec::new();
        };
        if filter.is_empty() {
            return items.iter().map(String::as_str).collect();
        }
        let needle = filter.to_lowercase();
        items
            .iter()
            .filter(|item| item.to_lowercase().contains(&needle))
            .map(String::as_str)
            .collect()
    }

    /// Handles a key event while this overlay is active.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<OverlayOutcome> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.code == KeyCode::Esc {
            return Some(OverlayOutcome::Dismissed);
        }

        match self {
            Self::Select {
                items,
                selected,
                filter,
                ..
            } => handle_select_key(items, selected, filter, key),

            Self::Confirm { selected, .. } => handle_confirm_key(selected, key),

            Self::Input { value, cursor, .. } => handle_input_key(value, cursor, key),
        }
    }
}

fn handle_select_key(
    items: &[String],
    selected: &mut usize,
    filter: &mut String,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    let filtered: Vec<&str> = if filter.is_empty() {
        items.iter().map(String::as_str).collect()
    } else {
        let needle = filter.to_lowercase();
        items
            .iter()
            .filter(|item| item.to_lowercase().contains(&needle))
            .map(String::as_str)
            .collect()
    };

    match key.code {
        KeyCode::Up => {
            *selected = selected.saturating_sub(1);
            None
        }

        KeyCode::Down => {
            if !filtered.is_empty() {
                *selected = (*selected + 1).min(filtered.len() - 1);
            }
            None
        }

        KeyCode::Enter => filtered
            .get(*selected)
            .map(|item| OverlayOutcome::Selected((*item).to_owned())),

        KeyCode::Backspace => {
            filter.pop();
            *selected = 0;
            None
        }

        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            filter.push(ch);
            *selected = 0;
            None
        }

        _ => None,
    }
}

fn handle_confirm_key(selected: &mut bool, key: KeyEvent) -> Option<OverlayOutcome> {
    match key.code {
        KeyCode::Left | KeyCode::Right | KeyCode::Tab => {
            *selected = !*selected;
            None
        }

        KeyCode::Char('y' | 'Y') => {
            *selected = true;
            Some(OverlayOutcome::Confirmed(true))
        }

        KeyCode::Char('n' | 'N') => {
            *selected = false;
            Some(OverlayOutcome::Confirmed(false))
        }

        KeyCode::Enter => Some(OverlayOutcome::Confirmed(*selected)),

        _ => None,
    }
}

fn handle_input_key(
    value: &mut String,
    cursor: &mut usize,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    match key.code {
        KeyCode::Enter => Some(OverlayOutcome::Submitted(value.clone())),

        KeyCode::Backspace => {
            if *cursor > 0 {
                let prev = prev_char_boundary(value, *cursor);
                value.drain(prev..*cursor);
                *cursor = prev;
            }
            None
        }

        KeyCode::Delete => {
            if *cursor < value.len() {
                let next = next_char_boundary(value, *cursor);
                value.drain(*cursor..next);
            }
            None
        }

        KeyCode::Left => {
            *cursor = prev_char_boundary(value, *cursor);
            None
        }

        KeyCode::Right => {
            *cursor = next_char_boundary(value, *cursor);
            None
        }

        KeyCode::Home => {
            *cursor = 0;
            None
        }

        KeyCode::End => {
            *cursor = value.len();
            None
        }

        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            value.insert(*cursor, ch);
            *cursor += ch.len_utf8();
            None
        }

        _ => None,
    }
}

fn prev_char_boundary(text: &str, index: usize) -> usize {
    text[..index]
        .char_indices()
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

fn next_char_boundary(text: &str, index: usize) -> usize {
    text[index..]
        .chars()
        .next()
        .map_or(text.len(), |ch| index + ch.len_utf8())
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{Overlay, OverlayOutcome};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn select_filters_navigates_and_picks_item() {
        let mut overlay = Overlay::select(
            "Choose model",
            vec![
                "gemini-4-hydrogen".into(),
                "claude-sonnet-5-5".into(),
                "gpt-6.2".into(),
            ],
        );

        assert_eq!(overlay.filtered_items().len(), 3);
        assert_eq!(overlay.handle_key(key(KeyCode::Down)), None);
        assert_eq!(overlay.handle_key(key(KeyCode::Up)), None);

        // Filter to "gpt"
        overlay.handle_key(key(KeyCode::Char('g')));
        overlay.handle_key(key(KeyCode::Char('p')));
        assert_eq!(overlay.filtered_items(), vec!["gpt-6.2"]);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected("gpt-6.2".into()))
        );

        // Backspace restores items
        overlay.handle_key(key(KeyCode::Backspace));
        assert_eq!(overlay.filtered_items().len(), 2);

        // Esc dismisses
        assert_eq!(
            overlay.handle_key(key(KeyCode::Esc)),
            Some(OverlayOutcome::Dismissed)
        );
    }

    #[test]
    fn confirm_toggles_and_submits() {
        let mut overlay = Overlay::confirm("Clear transcript", "Discard current history?");
        assert_eq!(overlay.handle_key(key(KeyCode::Right)), None);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Confirmed(false))
        );
        assert_eq!(
            overlay.handle_key(key(KeyCode::Char('y'))),
            Some(OverlayOutcome::Confirmed(true))
        );
        assert_eq!(
            overlay.handle_key(key(KeyCode::Char('n'))),
            Some(OverlayOutcome::Confirmed(false))
        );
    }

    #[test]
    fn input_edits_utf8_and_submits() {
        let mut overlay = Overlay::input("Rename");
        overlay.handle_key(key(KeyCode::Char('a')));
        overlay.handle_key(key(KeyCode::Char('é')));
        overlay.handle_key(key(KeyCode::Left));
        overlay.handle_key(key(KeyCode::Char('b')));
        overlay.handle_key(key(KeyCode::Home));
        overlay.handle_key(key(KeyCode::Delete));
        overlay.handle_key(key(KeyCode::End));
        overlay.handle_key(key(KeyCode::Backspace));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Submitted("b".into()))
        );
    }
}
