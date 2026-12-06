//! Non-blocking inline overlay primitives rendered between the transcript and input box.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::input::keymap::CommandId;
use crate::input::text_input::TextCursor;

/// Action executed when a command palette entry is selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteTarget {
    /// Dispatch a registered slash command by canonical name (without leading `/`).
    SlashCommand(String),
    /// Execute a keymap [`CommandId`] directly.
    KeyAction(CommandId),
}

/// Single searchable entry shown in [`Overlay::Palette`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    /// Display label (for example `"/help"` or `"toggle-expand"`).
    pub name: String,
    /// Concise one-line description.
    pub description: String,
    /// Optional formatted keybinding hint (for example `"Ctrl+O"`).
    pub shortcut: Option<String>,
    /// Target action executed when the entry is chosen.
    pub target: PaletteTarget,
}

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
    /// Binary yes / no confirmation prompt.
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
    /// Searchable command palette over slash commands and key actions.
    Palette {
        /// Heading shown in the overlay border.
        title: String,
        /// Candidate palette entries.
        entries: Vec<PaletteEntry>,
        /// Index into the currently filtered entries.
        selected: usize,
        /// Case-insensitive filter query typed by the user.
        query: String,
        /// Cursor byte offset within `query`.
        cursor: usize,
    },
}

/// Result produced when an [`Overlay`] completes or is dismissed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayOutcome {
    /// User chose an item from [`Overlay::Select`], carrying its original index and text.
    Selected {
        /// Zero-based index of the chosen item in the unfiltered `items` list.
        index: usize,
        /// Text of the chosen item.
        value: String,
    },
    /// User answered [`Overlay::Confirm`].
    Confirmed(bool),
    /// User submitted text from [`Overlay::Input`].
    Submitted(String),
    /// User chose an entry from [`Overlay::Palette`].
    PaletteSelected(PaletteTarget),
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

    /// Creates a new [`Overlay::Palette`] with an empty search query.
    pub fn palette(title: impl Into<String>, entries: Vec<PaletteEntry>) -> Self {
        Self::Palette {
            title: title.into(),
            entries,
            selected: 0,
            query: String::new(),
            cursor: 0,
        }
    }

    /// Returns the filtered items for [`Overlay::Select`], or an empty slice for other variants.
    pub fn filtered_items(&self) -> Vec<&str> {
        let Self::Select { items, filter, .. } = self else {
            return Vec::new();
        };
        filter_items(items, filter)
    }

    /// Returns the filtered entries for [`Overlay::Palette`], or an empty slice for other variants.
    pub fn filtered_palette_entries(&self) -> Vec<&PaletteEntry> {
        let Self::Palette { entries, query, .. } = self else {
            return Vec::new();
        };
        filter_palette_entries(entries, query)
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

            Self::Palette {
                entries,
                selected,
                query,
                cursor,
                ..
            } => handle_palette_key(entries, selected, query, cursor, key),
        }
    }

    /// Selects and confirms a binary choice when this overlay is [`Overlay::Confirm`].
    pub const fn confirm_choice(&mut self, confirmed: bool) -> Option<OverlayOutcome> {
        let Self::Confirm { selected, .. } = self else {
            return None;
        };
        *selected = confirmed;
        Some(OverlayOutcome::Confirmed(confirmed))
    }

    /// Selects and activates the item at `filtered_idx` for [`Overlay::Select`] or
    /// [`Overlay::Palette`].
    pub fn select_filtered_row(&mut self, filtered_idx: usize) -> Option<OverlayOutcome> {
        match self {
            Self::Select {
                items,
                selected,
                filter,
                ..
            } => {
                let filtered = filter_items_indexed(items, filter);
                let &(index, item) = filtered.get(filtered_idx)?;
                *selected = filtered_idx;
                Some(OverlayOutcome::Selected {
                    index,
                    value: item.to_owned(),
                })
            }

            Self::Palette {
                entries,
                selected,
                query,
                ..
            } => {
                let filtered = filter_palette_entries(entries, query);
                let entry = filtered.get(filtered_idx)?;
                *selected = filtered_idx;
                Some(OverlayOutcome::PaletteSelected(entry.target.clone()))
            }

            Self::Confirm { .. } | Self::Input { .. } => None,
        }
    }

    /// Moves the highlighted row by `delta` for list-based overlays, clamping to valid bounds.
    pub fn move_selection(&mut self, delta: isize) {
        let (selected, len) = match self {
            Self::Select {
                items,
                selected,
                filter,
                ..
            } => (selected, filter_items_indexed(items, filter).len()),

            Self::Palette {
                entries,
                selected,
                query,
                ..
            } => (selected, filter_palette_entries(entries, query).len()),

            Self::Confirm { .. } | Self::Input { .. } => return,
        };
        if len == 0 {
            *selected = 0;
        } else if delta < 0 {
            *selected = selected.saturating_sub(delta.unsigned_abs());
        } else {
            *selected = (*selected + delta.unsigned_abs()).min(len - 1);
        }
    }
}

fn filter_items_indexed<'a>(items: &'a [String], filter: &str) -> Vec<(usize, &'a str)> {
    if filter.is_empty() {
        return items
            .iter()
            .enumerate()
            .map(|(idx, item)| (idx, item.as_str()))
            .collect();
    }
    let needle = filter.to_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.to_lowercase().contains(&needle))
        .map(|(idx, item)| (idx, item.as_str()))
        .collect()
}

fn filter_items<'a>(items: &'a [String], filter: &str) -> Vec<&'a str> {
    filter_items_indexed(items, filter)
        .into_iter()
        .map(|(_, item)| item)
        .collect()
}

fn handle_select_key(
    items: &[String],
    selected: &mut usize,
    filter: &mut String,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    let filtered = filter_items_indexed(items, filter);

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
            .map(|&(index, item)| OverlayOutcome::Selected {
                index,
                value: item.to_owned(),
            }),

        KeyCode::Backspace => {
            filter.pop();
            *selected = 0;
            None
        }

        KeyCode::Char('r') if key.modifiers == KeyModifiers::CONTROL => {
            if !filtered.is_empty() {
                *selected = (*selected + 1) % filtered.len();
            }
            None
        }

        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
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

fn filter_palette_entries<'a>(entries: &'a [PaletteEntry], query: &str) -> Vec<&'a PaletteEntry> {
    if query.is_empty() {
        return entries.iter().collect();
    }
    let needle = query.to_lowercase();
    entries
        .iter()
        .filter(|entry| {
            entry.name.to_lowercase().contains(&needle)
                || entry.description.to_lowercase().contains(&needle)
                || entry
                    .shortcut
                    .as_deref()
                    .is_some_and(|s| s.to_lowercase().contains(&needle))
        })
        .collect()
}

fn handle_input_key(
    value: &mut String,
    cursor: &mut usize,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    if matches!(
        (key.code, key.modifiers),
        (KeyCode::Enter, KeyModifiers::NONE)
    ) {
        return Some(OverlayOutcome::Submitted(value.clone()));
    }
    _ = handle_text_cursor_key(value, cursor, key);
    None
}

fn handle_palette_key(
    entries: &[PaletteEntry],
    selected: &mut usize,
    query: &mut String,
    cursor: &mut usize,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    let filtered = filter_palette_entries(entries, query);
    match (key.code, key.modifiers) {
        (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
            *selected = selected.saturating_sub(1);
            None
        }

        (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
            if !filtered.is_empty() {
                *selected = (*selected + 1).min(filtered.len() - 1);
            }
            None
        }

        (KeyCode::Enter, KeyModifiers::NONE) => filtered
            .get(*selected)
            .map(|entry| OverlayOutcome::PaletteSelected(entry.target.clone())),

        _ => {
            if handle_text_cursor_key(query, cursor, key) {
                *selected = 0;
            }
            None
        }
    }
}

fn handle_text_cursor_key(value: &mut String, cursor: &mut usize, key: KeyEvent) -> bool {
    let before_len = value.len();
    let mut editor = TextCursor::new(value, cursor);
    match (key.code, key.modifiers) {
        (KeyCode::Backspace, KeyModifiers::NONE) | (KeyCode::Char('h'), KeyModifiers::CONTROL) => {
            editor.backspace();
            value.len() != before_len
        }

        (KeyCode::Delete, KeyModifiers::NONE) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
            editor.delete();
            value.len() != before_len
        }

        (KeyCode::Left, KeyModifiers::NONE) | (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
            editor.move_left();
            false
        }

        (KeyCode::Right, KeyModifiers::NONE) | (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
            editor.move_right();
            false
        }

        (KeyCode::Home, KeyModifiers::NONE) => {
            editor.move_home();
            false
        }

        (KeyCode::End, KeyModifiers::NONE) => {
            editor.move_end();
            false
        }

        (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
            editor.move_line_start();
            false
        }

        (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
            editor.move_line_end();
            false
        }

        (KeyCode::Char('b'), KeyModifiers::ALT) | (KeyCode::Left, KeyModifiers::CONTROL) => {
            editor.move_word_left();
            false
        }

        (KeyCode::Char('f'), KeyModifiers::ALT) | (KeyCode::Right, KeyModifiers::CONTROL) => {
            editor.move_word_right();
            false
        }

        (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
            editor.kill_to_line_start();
            value.len() != before_len
        }

        (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
            editor.kill_to_line_end();
            value.len() != before_len
        }

        (KeyCode::Char('w'), KeyModifiers::CONTROL)
        | (KeyCode::Backspace, KeyModifiers::ALT | KeyModifiers::CONTROL) => {
            editor.kill_word_left();
            value.len() != before_len
        }

        (KeyCode::Char('d'), KeyModifiers::ALT) | (KeyCode::Delete, KeyModifiers::CONTROL) => {
            editor.kill_word_right();
            value.len() != before_len
        }

        (KeyCode::Char(ch), mods)
            if !mods
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            editor.insert_char(ch);
            true
        }

        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{Overlay, OverlayOutcome, PaletteEntry, PaletteTarget};
    use crate::input::keymap::CommandId;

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
            Some(OverlayOutcome::Selected {
                index: 2,
                value: "gpt-6.2".into(),
            })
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

    #[test]
    fn input_supports_readline_chords_and_ignores_unbound_alt() {
        let mut overlay = Overlay::input("Prompt");
        for ch in "one two three".chars() {
            overlay.handle_key(key(KeyCode::Char(ch)));
        }

        // Unbound Alt+x must not insert `'x'`.
        overlay.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        // Move to start, forward one word, then kill to line end.
        overlay.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Submitted("one".into()))
        );

        // Append more text, move word left, kill word right, kill word left, kill to line start.
        for ch in " two three".chars() {
            overlay.handle_key(key(KeyCode::Char(ch)));
        }
        overlay.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Submitted(String::new()))
        );
    }

    #[test]
    fn select_cycles_on_ctrl_r_and_ignores_unbound_alt() {
        let mut overlay = Overlay::select(
            "History",
            vec!["alpha".into(), "beta".into(), "gamma".into()],
        );

        // Unbound Alt+x must not modify the filter.
        overlay.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        assert_eq!(overlay.filtered_items(), vec!["alpha", "beta", "gamma"]);

        // Ctrl+R cycles through matches and wraps around.
        overlay.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        overlay.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 2,
                value: "gamma".into(),
            })
        );
        overlay.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 0,
                value: "alpha".into(),
            })
        );

        // Ctrl+R on an empty filter result is a safe no-op.
        overlay.handle_key(key(KeyCode::Char('z')));
        assert_eq!(overlay.filtered_items(), [] as [&str; 0]);
        assert_eq!(
            overlay.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            None
        );
    }

    #[test]
    fn palette_filters_navigates_and_selects_targets() {
        let entries = vec![
            PaletteEntry {
                name: "/help".into(),
                description: "Show available slash commands and keybindings".into(),
                shortcut: None,
                target: PaletteTarget::SlashCommand("help".into()),
            },
            PaletteEntry {
                name: "toggle-expand".into(),
                description: "Toggle expanded thinking and tool output".into(),
                shortcut: Some("Ctrl+O".into()),
                target: PaletteTarget::KeyAction(CommandId::ToggleExpand),
            },
            PaletteEntry {
                name: "clear-screen".into(),
                description: "Clear screen (keep recent turns)".into(),
                shortcut: Some("Ctrl+L".into()),
                target: PaletteTarget::KeyAction(CommandId::ClearScreen),
            },
        ];

        let mut overlay = Overlay::palette("Command Palette", entries);
        assert_eq!(overlay.filtered_palette_entries().len(), 3);

        // Navigate with Down / Ctrl+N and Up / Ctrl+P.
        assert_eq!(overlay.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            overlay.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(
            overlay.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::PaletteSelected(PaletteTarget::KeyAction(
                CommandId::ToggleExpand
            )))
        );

        // Typing resets selection and filters by shortcut, name, or description.
        for ch in "ctrl+l".chars() {
            overlay.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(overlay.filtered_palette_entries().len(), 1);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::PaletteSelected(PaletteTarget::KeyAction(
                CommandId::ClearScreen
            )))
        );

        assert_eq!(
            overlay.handle_key(key(KeyCode::Esc)),
            Some(OverlayOutcome::Dismissed)
        );
    }
}
