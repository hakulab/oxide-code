//! Non-blocking inline overlay primitives rendered between the transcript and input box.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::input::is_subsequence;
use crate::input::keymap::CommandId;
use crate::input::plain_char;
use crate::input::text_input::TextCursor;

/// Number of lines scrolled by `PageUp` and `PageDown` inside [`Overlay::Info`] and
/// [`Overlay::PluginStatus`].
const INFO_PAGE_SCROLL_STEP: u16 = 5;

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

/// Shared state for filterable single-choice list overlays ([`Overlay::Select`] and
/// [`Overlay::Palette`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterableList<T> {
    /// Candidate items before filtering.
    pub items: Vec<T>,
    /// Index into the currently filtered items.
    pub selected: usize,
    /// Case-insensitive filter query typed by the user.
    pub query: String,
    /// Cursor byte offset within `query`.
    pub cursor: usize,
}

impl<T> FilterableList<T> {
    /// Creates a new filterable list with an empty query and selection at index `0`.
    #[must_use]
    pub const fn new(items: Vec<T>) -> Self {
        Self {
            items,
            selected: 0,
            query: String::new(),
            cursor: 0,
        }
    }

    /// Moves `self.selected` by `delta`, clamping to `0..filtered_len` (or `0` when empty).
    pub fn move_selection(&mut self, delta: isize, filtered_len: usize) {
        self.selected = clamp_move(self.selected, delta, filtered_len);
    }

    /// Advances `self.selected` by one, wrapping around `filtered_len`.
    pub const fn cycle_next(&mut self, filtered_len: usize) {
        if filtered_len > 0 {
            self.selected = (self.selected + 1) % filtered_len;
        }
    }

    /// Handles shared navigation and query cursor-editing keys.
    ///
    /// Returns `Some(selected_index)` when the user confirms with `Enter` while the filtered
    /// list is non-empty.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        filtered_len: impl FnOnce(&Self) -> usize,
    ) -> Option<usize> {
        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                self.selected = self.selected.saturating_sub(1);
                None
            }

            (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                let len = filtered_len(self);
                if len > 0 {
                    self.selected = (self.selected + 1).min(len - 1);
                }
                None
            }

            (KeyCode::Enter, KeyModifiers::NONE) => {
                let len = filtered_len(self);
                (self.selected < len).then_some(self.selected)
            }

            _ => {
                if handle_text_cursor_key(&mut self.query, &mut self.cursor, key) {
                    self.selected = 0;
                }
                None
            }
        }
    }
}

/// Interactive overlay primitive shown above the input box without obscuring the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// Filterable single-choice list.
    Select {
        /// Heading shown in the overlay border.
        title: String,
        /// Filterable candidate items and selection state.
        list: FilterableList<String>,
        /// Optional read-only informational lines rendered below the list (for example active
        /// hooks and guard rules in `/mode`).
        details: Vec<String>,
    },
    /// Binary choice confirmation prompt (such as yes / no or tool permission approval).
    Confirm {
        /// Heading shown in the overlay border.
        title: String,
        /// Prompt message displayed inside the overlay.
        message: String,
        /// Currently highlighted choice (`true` = confirm / allow, `false` = cancel / deny).
        selected: bool,
        /// Display label for the affirmative (`true`) button.
        confirm_label: String,
        /// Display label for the negative (`false`) button.
        cancel_label: String,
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
        /// Filterable palette entries and selection state.
        list: FilterableList<PaletteEntry>,
    },
    /// Scrollable read-only Markdown panel (for example `/btw` side question answers).
    Info {
        /// Heading shown in the overlay border.
        title: String,
        /// Markdown body content.
        body: String,
        /// Whether content is still streaming in.
        streaming: bool,
        /// Vertical scroll offset in lines from the top (`0` = top), clamped during render.
        scroll: Cell<u16>,
    },
    /// Live scrollable plugin and child-service status panel opened by `/plugin`.
    PluginStatus {
        /// Vertical scroll offset in lines from the top (`0` = top), clamped during render.
        scroll: Cell<u16>,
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
    /// User answered [`Overlay::Confirm`] (`true` = confirm / allow, `false` = cancel / deny).
    Confirmed(bool),
    /// User submitted text from [`Overlay::Input`].
    Submitted(String),
    /// User chose an entry from [`Overlay::Palette`].
    PaletteSelected(PaletteTarget),
    /// User requested copying the body of [`Overlay::Info`] to the clipboard.
    Copied(String),
    /// User requested a non-blocking plugin reload from [`Overlay::PluginStatus`].
    ReloadPlugins,
    /// User dismissed the overlay with `Esc` (or `Enter` on [`Overlay::Info`], `q` on
    /// [`Overlay::PluginStatus`]).
    Dismissed,
}

impl Overlay {
    /// Creates a new [`Overlay::Select`] with no initial filter.
    pub fn select(title: impl Into<String>, items: Vec<String>) -> Self {
        Self::select_with_selected(title, items, 0)
    }

    /// Creates a new [`Overlay::Select`] with no initial filter and `selected` pre-highlighted.
    pub fn select_with_selected(
        title: impl Into<String>,
        items: Vec<String>,
        selected: usize,
    ) -> Self {
        let mut list = FilterableList::new(items);
        if !list.items.is_empty() {
            list.selected = selected.min(list.items.len() - 1);
        }
        Self::Select {
            title: title.into(),
            list,
            details: Vec::new(),
        }
    }

    /// Creates a new [`Overlay::Select`] with an initial selection index and optional read-only
    /// detail lines rendered below the selectable items.
    pub fn select_with_details(
        title: impl Into<String>,
        items: Vec<String>,
        selected: usize,
        details: Vec<String>,
    ) -> Self {
        let mut list = FilterableList::new(items);
        if !list.items.is_empty() {
            list.selected = selected.min(list.items.len() - 1);
        }
        Self::Select {
            title: title.into(),
            list,
            details,
        }
    }

    /// Creates a new [`Overlay::Confirm`] defaulting to `Yes`.
    pub fn confirm(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self::confirm_with_default(title, message, true)
    }

    /// Creates a new [`Overlay::Confirm`] with an explicit initial selection (`true` = Yes,
    /// `false` = No).
    pub fn confirm_with_default(
        title: impl Into<String>,
        message: impl Into<String>,
        default_selected: bool,
    ) -> Self {
        Self::Confirm {
            title: title.into(),
            message: message.into(),
            selected: default_selected,
            confirm_label: "[Yes]".into(),
            cancel_label: "[No]".into(),
        }
    }

    /// Creates a new binary permission [`Overlay::Confirm`] defaulting to `Deny` (`false`).
    pub fn permission(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self::confirm_with_labels(title, message, false, "[y] Allow", "[n] Deny")
    }

    /// Creates a new [`Overlay::Confirm`] with explicit initial selection and button labels.
    pub fn confirm_with_labels(
        title: impl Into<String>,
        message: impl Into<String>,
        default_selected: bool,
        confirm_label: impl Into<String>,
        cancel_label: impl Into<String>,
    ) -> Self {
        Self::Confirm {
            title: title.into(),
            message: message.into(),
            selected: default_selected,
            confirm_label: confirm_label.into(),
            cancel_label: cancel_label.into(),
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
            list: FilterableList::new(entries),
        }
    }

    /// Creates a new [`Overlay::Info`] scrolled to the top.
    pub fn info(title: impl Into<String>, body: impl Into<String>, streaming: bool) -> Self {
        Self::Info {
            title: title.into(),
            body: body.into(),
            streaming,
            scroll: Cell::new(0),
        }
    }

    /// Creates a new [`Overlay::PluginStatus`] scrolled to the top.
    #[must_use]
    pub const fn plugin_status() -> Self {
        Self::PluginStatus {
            scroll: Cell::new(0),
        }
    }

    /// Returns the filtered items for [`Overlay::Select`], or an empty vec for other variants.
    pub fn filtered_items(&self) -> Vec<&str> {
        let Self::Select { list, .. } = self else {
            return Vec::new();
        };
        filter_items(&list.items, &list.query)
    }

    /// Returns the filtered entries for [`Overlay::Palette`], or an empty vec for other variants.
    pub fn filtered_palette_entries(&self) -> Vec<&PaletteEntry> {
        let Self::Palette { list, .. } = self else {
            return Vec::new();
        };
        filter_palette_entries(&list.items, &list.query)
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
            Self::Select { list, .. } => handle_select_key(list, key),

            Self::Confirm { selected, .. } => handle_confirm_key(selected, key),

            Self::Input { value, cursor, .. } => handle_input_key(value, cursor, key),

            Self::Palette { list, .. } => handle_palette_key(list, key),

            Self::Info { body, scroll, .. } => handle_info_key(body, scroll, key),

            Self::PluginStatus { scroll } => handle_plugin_status_key(scroll, key),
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
            Self::Select { list, .. } => {
                let filtered = filter_items_indexed(&list.items, &list.query);
                let &(index, item) = filtered.get(filtered_idx)?;
                list.selected = filtered_idx;
                Some(OverlayOutcome::Selected {
                    index,
                    value: item.to_owned(),
                })
            }

            Self::Palette { list, .. } => {
                let filtered = filter_palette_entries(&list.items, &list.query);
                let entry = filtered.get(filtered_idx)?;
                list.selected = filtered_idx;
                Some(OverlayOutcome::PaletteSelected(entry.target.clone()))
            }

            Self::Confirm { .. }
            | Self::Input { .. }
            | Self::Info { .. }
            | Self::PluginStatus { .. } => None,
        }
    }

    /// Moves the highlighted row by `delta` for list-based overlays, clamping to valid bounds.
    pub fn move_selection(&mut self, delta: isize) {
        match self {
            Self::Select { list, .. } => {
                let len = filter_items_indexed(&list.items, &list.query).len();
                list.move_selection(delta, len);
            }

            Self::Palette { list, .. } => {
                let len = filter_palette_entries(&list.items, &list.query).len();
                list.move_selection(delta, len);
            }

            Self::Confirm { .. }
            | Self::Input { .. }
            | Self::Info { .. }
            | Self::PluginStatus { .. } => {}
        }
    }

    /// Scrolls an [`Overlay::Info`] or [`Overlay::PluginStatus`] body vertically by `lines`.
    pub fn scroll_info(&self, lines: u16, up: bool) {
        let (Self::Info { scroll, .. } | Self::PluginStatus { scroll }) = self else {
            return;
        };
        let next = if up {
            scroll.get().saturating_sub(lines)
        } else {
            scroll.get().saturating_add(lines)
        };
        scroll.set(next);
    }
}

/// Moves a list selection index by `delta`, clamping to `0..len` (or `0` when empty).
pub(crate) fn clamp_move(selected: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        0
    } else if delta < 0 {
        selected.saturating_sub(delta.unsigned_abs())
    } else {
        selected.saturating_add(delta.unsigned_abs()).min(len - 1)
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

fn handle_select_key(list: &mut FilterableList<String>, key: KeyEvent) -> Option<OverlayOutcome> {
    if matches!(
        (key.code, key.modifiers),
        (KeyCode::Char('r'), KeyModifiers::CONTROL)
    ) {
        let len = filter_items_indexed(&list.items, &list.query).len();
        list.cycle_next(len);
        return None;
    }

    let chosen = list.handle_key(key, |l| filter_items_indexed(&l.items, &l.query).len())?;
    let filtered = filter_items_indexed(&list.items, &list.query);
    let &(index, item) = filtered.get(chosen)?;
    Some(OverlayOutcome::Selected {
        index,
        value: item.to_owned(),
    })
}

fn handle_confirm_key(selected: &mut bool, key: KeyEvent) -> Option<OverlayOutcome> {
    match key.code {
        KeyCode::Left
        | KeyCode::Right
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Tab
        | KeyCode::BackTab => {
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
    let query_bare = needle.strip_prefix('/').unwrap_or(&needle);
    let slash_prefixed = needle.starts_with('/');
    entries
        .iter()
        .filter(|entry| {
            let name_lower = entry.name.to_lowercase();
            if name_lower.contains(&needle) {
                return true;
            }
            if !query_bare.is_empty() && (!slash_prefixed || name_lower.starts_with('/')) {
                let bare_name = name_lower.strip_prefix('/').unwrap_or(&name_lower);
                if is_subsequence(bare_name, query_bare) {
                    return true;
                }
            }
            entry.description.to_lowercase().contains(&needle)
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
    list: &mut FilterableList<PaletteEntry>,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    let chosen = list.handle_key(key, |l| filter_palette_entries(&l.items, &l.query).len())?;
    let filtered = filter_palette_entries(&list.items, &list.query);
    let entry = filtered.get(chosen)?;
    Some(OverlayOutcome::PaletteSelected(entry.target.clone()))
}

fn handle_scroll_key(scroll: &Cell<u16>, key: KeyEvent, allow_jk: bool) -> bool {
    match (key.code, key.modifiers) {
        (KeyCode::Up, KeyModifiers::NONE) => {
            scroll.set(scroll.get().saturating_sub(1));
            true
        }

        (KeyCode::Char('k'), KeyModifiers::NONE) if allow_jk => {
            scroll.set(scroll.get().saturating_sub(1));
            true
        }

        (KeyCode::Down, KeyModifiers::NONE) => {
            scroll.set(scroll.get().saturating_add(1));
            true
        }

        (KeyCode::Char('j'), KeyModifiers::NONE) if allow_jk => {
            scroll.set(scroll.get().saturating_add(1));
            true
        }

        (KeyCode::PageUp, KeyModifiers::NONE) => {
            scroll.set(scroll.get().saturating_sub(INFO_PAGE_SCROLL_STEP));
            true
        }

        (KeyCode::PageDown, KeyModifiers::NONE) => {
            scroll.set(scroll.get().saturating_add(INFO_PAGE_SCROLL_STEP));
            true
        }

        _ => false,
    }
}

fn handle_info_key(body: &str, scroll: &Cell<u16>, key: KeyEvent) -> Option<OverlayOutcome> {
    if handle_scroll_key(scroll, key, false) {
        return None;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char('c'), KeyModifiers::NONE) => {
            (!body.is_empty()).then(|| OverlayOutcome::Copied(body.to_owned()))
        }

        (KeyCode::Enter, KeyModifiers::NONE) => Some(OverlayOutcome::Dismissed),

        _ => None,
    }
}

fn handle_plugin_status_key(scroll: &Cell<u16>, key: KeyEvent) -> Option<OverlayOutcome> {
    if handle_scroll_key(scroll, key, true) {
        return None;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char('r'), KeyModifiers::NONE) => Some(OverlayOutcome::ReloadPlugins),

        (KeyCode::Char('q'), KeyModifiers::NONE) => Some(OverlayOutcome::Dismissed),

        _ => None,
    }
}

pub(crate) fn handle_text_cursor_key(
    value: &mut String,
    cursor: &mut usize,
    key: KeyEvent,
) -> bool {
    let before_len = value.len();
    let mut editor = TextCursor::new(value, cursor);
    match (key.code, key.modifiers) {
        (KeyCode::Backspace, KeyModifiers::NONE) | (KeyCode::Char('h'), KeyModifiers::CONTROL) => {
            editor.backspace();
        }

        (KeyCode::Delete, KeyModifiers::NONE) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
            editor.delete();
        }

        (KeyCode::Left, KeyModifiers::NONE) | (KeyCode::Char('b'), KeyModifiers::CONTROL) => {
            editor.move_left();
        }

        (KeyCode::Right, KeyModifiers::NONE) | (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
            editor.move_right();
        }

        (KeyCode::Home, KeyModifiers::NONE) => {
            editor.move_home();
        }

        (KeyCode::End, KeyModifiers::NONE) => {
            editor.move_end();
        }

        (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
            editor.move_line_start();
        }

        (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
            editor.move_line_end();
        }

        (KeyCode::Char('b'), KeyModifiers::ALT) | (KeyCode::Left, KeyModifiers::CONTROL) => {
            editor.move_word_left();
        }

        (KeyCode::Char('f'), KeyModifiers::ALT) | (KeyCode::Right, KeyModifiers::CONTROL) => {
            editor.move_word_right();
        }

        (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
            editor.kill_to_line_start();
        }

        (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
            editor.kill_to_line_end();
        }

        (KeyCode::Char('w'), KeyModifiers::CONTROL)
        | (KeyCode::Backspace, KeyModifiers::ALT | KeyModifiers::CONTROL) => {
            editor.kill_word_left();
        }

        (KeyCode::Char('d'), KeyModifiers::ALT) | (KeyCode::Delete, KeyModifiers::CONTROL) => {
            editor.kill_word_right();
        }

        _ => {
            if let Some(ch) = plain_char(key) {
                editor.insert_char(ch);
            }
        }
    }
    value.len() != before_len
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};

    use super::{Overlay, OverlayOutcome, PaletteEntry, PaletteTarget};
    use crate::input::keymap::CommandId;
    use crate::test_support::{alt, ctrl, key};

    #[test]
    fn select_filters_navigates_and_picks_item() {
        let mut overlay = Overlay::select(
            "Choose model",
            vec![
                TEST_MODEL.into(),
                "alpha-model".into(),
                TEST_MODEL_ALT.into(),
            ],
        );

        assert_eq!(overlay.filtered_items().len(), 3);
        assert_eq!(overlay.handle_key(key(KeyCode::Down)), None);
        assert_eq!(overlay.handle_key(key(KeyCode::Up)), None);

        overlay.handle_key(key('a'));
        overlay.handle_key(key('l'));
        overlay.handle_key(key('t'));
        assert_eq!(overlay.filtered_items(), vec![TEST_MODEL_ALT]);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 2,
                value: TEST_MODEL_ALT.into(),
            })
        );

        overlay.handle_key(key(KeyCode::Backspace));
        assert_eq!(overlay.filtered_items().len(), 2);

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
            overlay.handle_key(key('y')),
            Some(OverlayOutcome::Confirmed(true))
        );
        assert_eq!(
            overlay.handle_key(key('n')),
            Some(OverlayOutcome::Confirmed(false))
        );
    }

    #[test]
    fn permission_defaults_to_deny_toggles_and_handles_binary_shortcuts() {
        let mut overlay = Overlay::permission("Permission Required", "Allow `bash`?");
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Confirmed(false))
        );

        for nav in [
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Tab,
            KeyCode::BackTab,
        ] {
            assert_eq!(overlay.handle_key(key(nav)), None);
        }
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Confirmed(false))
        );

        assert_eq!(overlay.handle_key(key(KeyCode::Tab)), None);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Confirmed(true))
        );

        assert_eq!(overlay.handle_key(key('s')), None);
        assert_eq!(overlay.handle_key(key('p')), None);
        assert_eq!(
            overlay.handle_key(key('y')),
            Some(OverlayOutcome::Confirmed(true))
        );
        assert_eq!(
            overlay.handle_key(key('N')),
            Some(OverlayOutcome::Confirmed(false))
        );
        assert_eq!(
            overlay.handle_key(key(KeyCode::Esc)),
            Some(OverlayOutcome::Dismissed)
        );
    }

    #[test]
    fn input_edits_utf8_and_submits() {
        let mut overlay = Overlay::input("Rename");
        overlay.handle_key(key('a'));
        overlay.handle_key(key('é'));
        overlay.handle_key(key(KeyCode::Left));
        overlay.handle_key(key('b'));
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
            overlay.handle_key(key(ch));
        }

        overlay.handle_key(alt('x'));
        overlay.handle_key(ctrl('a'));
        overlay.handle_key(alt('f'));
        overlay.handle_key(ctrl('k'));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Submitted("one".into()))
        );

        for ch in " two three".chars() {
            overlay.handle_key(key(ch));
        }
        overlay.handle_key(ctrl('e'));
        overlay.handle_key(ctrl('w'));
        overlay.handle_key(alt('b'));
        overlay.handle_key(alt('d'));
        overlay.handle_key(ctrl('f'));
        overlay.handle_key(ctrl('u'));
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

        overlay.handle_key(alt('x'));
        assert_eq!(overlay.filtered_items(), vec!["alpha", "beta", "gamma"]);

        overlay.handle_key(ctrl('r'));
        overlay.handle_key(ctrl('r'));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 2,
                value: "gamma".into(),
            })
        );
        overlay.handle_key(ctrl('r'));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 0,
                value: "alpha".into(),
            })
        );

        overlay.handle_key(key('z'));
        assert_eq!(overlay.filtered_items(), [] as [&str; 0]);
        assert_eq!(overlay.handle_key(ctrl('r')), None);
    }

    #[test]
    fn select_supports_cursor_editing_and_ctrl_navigation() {
        let mut overlay = Overlay::select(
            "Choose item",
            vec![
                "alpha-one".into(),
                "alpha-two".into(),
                "beta-one".into(),
                "café-two".into(),
            ],
        );

        assert_eq!(overlay.handle_key(ctrl('n')), None);
        assert_eq!(overlay.handle_key(ctrl('n')), None);
        assert_eq!(overlay.handle_key(ctrl('p')), None);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 1,
                value: "alpha-two".into(),
            })
        );

        for ch in "one".chars() {
            overlay.handle_key(key(ch));
        }
        assert_eq!(overlay.filtered_items(), vec!["alpha-one", "beta-one"]);
        overlay.handle_key(key(KeyCode::Down));
        overlay.handle_key(ctrl('a'));
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 2,
                value: "beta-one".into(),
            })
        );

        for ch in "alpha-".chars() {
            overlay.handle_key(key(ch));
        }
        assert_eq!(overlay.filtered_items(), vec!["alpha-one"]);

        overlay.handle_key(ctrl('k'));
        for ch in "two".chars() {
            overlay.handle_key(key(ch));
        }
        assert_eq!(overlay.filtered_items(), vec!["alpha-two"]);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 1,
                value: "alpha-two".into(),
            })
        );

        overlay.handle_key(ctrl('u'));
        for ch in "caé".chars() {
            overlay.handle_key(key(ch));
        }
        overlay.handle_key(key(KeyCode::Left));
        overlay.handle_key(key('f'));
        assert_eq!(overlay.filtered_items(), vec!["café-two"]);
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

        assert_eq!(overlay.handle_key(key(KeyCode::Down)), None);
        assert_eq!(overlay.handle_key(ctrl('n')), None);
        assert_eq!(overlay.handle_key(ctrl('p')), None);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::PaletteSelected(PaletteTarget::KeyAction(
                CommandId::ToggleExpand
            )))
        );

        for ch in "ctrl+l".chars() {
            overlay.handle_key(key(ch));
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

    #[test]
    fn palette_matches_plugin_commands_by_suffix_slash_prefix_and_fuzzy_query() {
        let entries = vec![
            PaletteEntry {
                name: "/ox-plugin-stats:stats".into(),
                description: "Usage statistics".into(),
                shortcut: None,
                target: PaletteTarget::SlashCommand("ox-plugin-stats:stats".into()),
            },
            PaletteEntry {
                name: "/alpha:deploy".into(),
                description: "Alpha deploy".into(),
                shortcut: None,
                target: PaletteTarget::SlashCommand("alpha:deploy".into()),
            },
            PaletteEntry {
                name: "clear-screen".into(),
                description: "Clear screen".into(),
                shortcut: Some("Ctrl+L".into()),
                target: PaletteTarget::KeyAction(CommandId::ClearScreen),
            },
        ];

        for query in ["/stats", "/sta", "stats", "sts", "ox-plugin-stats"] {
            let mut overlay = Overlay::palette("Command Palette", entries.clone());
            for ch in query.chars() {
                overlay.handle_key(key(ch));
            }
            let filtered = overlay.filtered_palette_entries();
            assert!(
                filtered.iter().any(|e| e.name == "/ox-plugin-stats:stats"),
                "query `{query}` should match `/ox-plugin-stats:stats`"
            );
            if query.starts_with('/') {
                assert!(
                    !filtered.iter().any(|e| e.name == "clear-screen"),
                    "slash-prefixed query `{query}` should not match key action"
                );
            }
        }
    }

    #[test]
    fn info_scrolls_copies_and_dismisses() {
        let mut empty = Overlay::info("btw: test", "", true);
        assert_eq!(empty.handle_key(key('c')), None);
        assert_eq!(
            empty.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Dismissed)
        );

        let mut overlay = Overlay::info("btw: test", "line 1\nline 2\nline 3", false);
        assert_eq!(overlay.handle_key(key(KeyCode::Down)), None);
        assert_eq!(overlay.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.get() == 6));

        assert_eq!(overlay.handle_key(key(KeyCode::Up)), None);
        assert_eq!(overlay.handle_key(key(KeyCode::PageUp)), None);
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.get() == 0));

        assert_eq!(overlay.handle_key(key(KeyCode::Up)), None);
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.get() == 0));

        assert_eq!(
            overlay.handle_key(key('c')),
            Some(OverlayOutcome::Copied("line 1\nline 2\nline 3".into()))
        );
        assert_eq!(
            overlay.handle_key(key(KeyCode::Esc)),
            Some(OverlayOutcome::Dismissed)
        );
    }

    #[test]
    fn plugin_status_scrolls_reloads_and_dismisses() {
        let mut overlay = Overlay::plugin_status();

        assert_eq!(overlay.handle_key(key(KeyCode::Down)), None);
        assert_eq!(overlay.handle_key(key('j')), None);
        assert_eq!(overlay.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(&overlay, Overlay::PluginStatus { scroll } if scroll.get() == 7));

        assert_eq!(overlay.handle_key(key('k')), None);
        assert_eq!(overlay.handle_key(key(KeyCode::Up)), None);
        assert_eq!(overlay.handle_key(key(KeyCode::PageUp)), None);
        assert!(matches!(&overlay, Overlay::PluginStatus { scroll } if scroll.get() == 0));

        assert_eq!(
            overlay.handle_key(key('r')),
            Some(OverlayOutcome::ReloadPlugins)
        );
        assert_eq!(
            overlay.handle_key(key('q')),
            Some(OverlayOutcome::Dismissed)
        );
        assert_eq!(
            overlay.handle_key(key(KeyCode::Esc)),
            Some(OverlayOutcome::Dismissed)
        );
    }
}
