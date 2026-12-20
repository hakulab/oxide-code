//! Non-blocking inline overlay primitives rendered between the transcript and input box.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;

pub use crate::input::inspector::{
    InspectorAction, InspectorItem, InspectorItemId, InspectorState, InspectorStatus,
};
use crate::input::is_subsequence;
use crate::input::keymap::CommandId;
use crate::input::plain_char;
use crate::input::text_input::TextCursor;

pub(super) const INFO_PAGE_SCROLL_STEP: u16 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteTarget {
    /// Canonical command name without the leading `/`.
    SlashCommand(String),
    KeyAction(CommandId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    pub name: String,
    pub description: String,
    pub shortcut: Option<String>,
    pub target: PaletteTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterableList<T> {
    pub items: Vec<T>,
    /// Index into the currently filtered items.
    pub selected: usize,
    pub query: String,
    /// Byte offset within `query`.
    pub cursor: usize,
}

impl<T> FilterableList<T> {
    #[must_use]
    pub const fn new(items: Vec<T>) -> Self {
        Self {
            items,
            selected: 0,
            query: String::new(),
            cursor: 0,
        }
    }

    pub fn move_selection(&mut self, delta: isize, filtered_len: usize) {
        self.selected = clamp_move(self.selected, delta, filtered_len);
    }

    /// Wraps around `filtered_len`.
    pub const fn cycle_next(&mut self, filtered_len: usize) {
        if filtered_len > 0 {
            self.selected = (self.selected + 1) % filtered_len;
        }
    }

    /// Returns `Some(filtered_index)` on `Enter` when the filtered list is non-empty.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionChoice {
    AllowOnce,
    AllowSession,
    DenyOnce,
    DenySession,
}

impl PermissionChoice {
    const FOUR_OPTIONS: [Self; 4] = [
        Self::AllowOnce,
        Self::AllowSession,
        Self::DenyOnce,
        Self::DenySession,
    ];
    const TWO_OPTIONS: [Self; 2] = [Self::AllowOnce, Self::DenyOnce];

    #[must_use]
    pub const fn options(allow_session: bool) -> &'static [Self] {
        if allow_session {
            &Self::FOUR_OPTIONS
        } else {
            &Self::TWO_OPTIONS
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "[y] Allow once",
            Self::AllowSession => "[a] Allow in this session",
            Self::DenyOnce => "[n] Deny",
            Self::DenySession => "[d] Deny in this session",
        }
    }

    #[must_use]
    pub const fn decision(self) -> PermissionDecision {
        match self {
            Self::AllowOnce | Self::AllowSession => PermissionDecision::Allow,
            Self::DenyOnce | Self::DenySession => PermissionDecision::Deny,
        }
    }

    #[must_use]
    pub const fn scope(self) -> PermissionDecisionScope {
        match self {
            Self::AllowOnce | Self::DenyOnce => PermissionDecisionScope::Once,
            Self::AllowSession | Self::DenySession => PermissionDecisionScope::Session,
        }
    }
}

/// Vertical scroll and viewport state for confirmation and permission modal bodies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptScroll {
    offset: Cell<u16>,
    max_scroll: Cell<u16>,
    page_step: Cell<u16>,
}

impl PromptScroll {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            offset: Cell::new(0),
            max_scroll: Cell::new(0),
            page_step: Cell::new(0),
        }
    }

    #[must_use]
    pub fn offset(&self) -> u16 {
        self.offset.get()
    }

    #[must_use]
    pub fn is_scrollable(&self) -> bool {
        self.max_scroll.get() > 0
    }

    #[must_use]
    pub fn page_step(&self) -> u16 {
        let step = self.page_step.get();
        if step > 0 {
            step
        } else {
            INFO_PAGE_SCROLL_STEP
        }
    }

    /// Clamps the current scroll offset to `max_scroll` and records the visible body height for
    /// viewport-sized page jumps.
    pub fn sync_viewport(&self, max_scroll: u16, visible_rows: u16) -> u16 {
        let clamped = self.offset.get().min(max_scroll);
        self.offset.set(clamped);
        self.max_scroll.set(max_scroll);
        self.page_step.set(visible_rows);
        clamped
    }

    pub fn scroll_by(&self, lines: u16, up: bool) {
        let next = if up {
            self.offset.get().saturating_sub(lines)
        } else {
            let max_scroll = self.max_scroll.get();
            let raw = self.offset.get().saturating_add(lines);
            if max_scroll > 0 || self.page_step.get() > 0 {
                raw.min(max_scroll)
            } else {
                raw
            }
        };
        self.offset.set(next);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    Select {
        title: String,
        list: FilterableList<String>,
        /// Read-only lines rendered below the list.
        details: Vec<String>,
    },
    Confirm {
        title: String,
        message: String,
        /// `true` = confirm / allow, `false` = cancel / deny.
        selected: bool,
        confirm_label: String,
        cancel_label: String,
        /// Scroll offset and viewport metrics for `message`, synced during render.
        scroll: PromptScroll,
    },
    Permission {
        title: String,
        message: String,
        /// Serialized tool arguments rendered as literal inline-code lines after `message`.
        arguments: Option<String>,
        session_rule: Option<String>,
        allow_session: bool,
        selected: PermissionChoice,
        /// Scroll offset and viewport metrics for `message`, synced during render.
        scroll: PromptScroll,
    },
    Input {
        title: String,
        value: String,
        /// Byte offset within `value`.
        cursor: usize,
    },
    Palette {
        title: String,
        list: FilterableList<PaletteEntry>,
    },
    Info {
        title: String,
        body: String,
        streaming: bool,
        /// Lines scrolled from the top, clamped during render.
        scroll: Cell<u16>,
    },
    /// Selectable, expandable diagnostic and status tree.
    Inspector(InspectorState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayOutcome {
    Selected {
        /// Zero-based index in the unfiltered `items` list.
        index: usize,
        value: String,
    },
    Confirmed(bool),
    Permission(PermissionChoice),
    Submitted(String),
    PaletteSelected(PaletteTarget),
    Copied(String),
    /// Non-dismissing action triggered inside [`Overlay::Inspector`].
    InspectorAction {
        action_id: &'static str,
        /// Selected item ID for per-item actions, or `None` for global actions.
        item_id: Option<InspectorItemId>,
    },
    Dismissed,
}

impl Overlay {
    pub fn select(title: impl Into<String>, items: Vec<String>) -> Self {
        Self::select_with_selected(title, items, 0)
    }

    pub fn select_with_selected(
        title: impl Into<String>,
        items: Vec<String>,
        selected: usize,
    ) -> Self {
        Self::select_with_details(title, items, selected, Vec::new())
    }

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

    /// Defaults to `Yes` (`true`).
    pub fn confirm(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self::confirm_with_default(title, message, true)
    }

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
            scroll: PromptScroll::new(),
        }
    }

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
            scroll: PromptScroll::new(),
        }
    }

    /// Defaults to [`PermissionChoice::AllowOnce`].
    pub fn permission(
        title: impl Into<String>,
        message: impl Into<String>,
        allow_session: bool,
        session_rule: Option<String>,
    ) -> Self {
        Self::permission_with_arguments(title, message, None, allow_session, session_rule)
    }

    /// Defaults to [`PermissionChoice::AllowOnce`] and renders `arguments` as literal inline code
    /// separately from Markdown `message`.
    pub fn permission_with_arguments(
        title: impl Into<String>,
        message: impl Into<String>,
        arguments: Option<String>,
        allow_session: bool,
        session_rule: Option<String>,
    ) -> Self {
        Self::Permission {
            title: title.into(),
            message: message.into(),
            arguments,
            session_rule,
            allow_session,
            selected: PermissionChoice::AllowOnce,
            scroll: PromptScroll::new(),
        }
    }

    pub fn input(title: impl Into<String>) -> Self {
        Self::Input {
            title: title.into(),
            value: String::new(),
            cursor: 0,
        }
    }

    pub fn palette(title: impl Into<String>, entries: Vec<PaletteEntry>) -> Self {
        Self::Palette {
            title: title.into(),
            list: FilterableList::new(entries),
        }
    }

    pub fn info(title: impl Into<String>, body: impl Into<String>, streaming: bool) -> Self {
        Self::Info {
            title: title.into(),
            body: body.into(),
            streaming,
            scroll: Cell::new(0),
        }
    }

    #[must_use]
    pub const fn inspector(state: InspectorState) -> Self {
        Self::Inspector(state)
    }

    pub fn filtered_items(&self) -> Vec<&str> {
        let Self::Select { list, .. } = self else {
            return Vec::new();
        };
        filter_items(&list.items, &list.query)
    }

    /// Returns the unfiltered index of the currently highlighted row in [`Self::Select`].
    #[must_use]
    pub fn selected_unfiltered_index(&self) -> Option<usize> {
        let Self::Select { list, .. } = self else {
            return None;
        };
        let filtered = filter_items_indexed(&list.items, &list.query);
        filtered.get(list.selected).map(|&(idx, _)| idx)
    }

    pub fn filtered_palette_entries(&self) -> Vec<&PaletteEntry> {
        let Self::Palette { list, .. } = self else {
            return Vec::new();
        };
        filter_palette_entries(&list.items, &list.query)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<OverlayOutcome> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if key.code == KeyCode::Esc {
            return Some(OverlayOutcome::Dismissed);
        }

        match self {
            Self::Select { list, .. } => handle_select_key(list, key),

            Self::Confirm {
                selected, scroll, ..
            } => handle_confirm_key(selected, scroll, key),

            Self::Permission {
                allow_session,
                selected,
                scroll,
                ..
            } => handle_permission_key(*allow_session, selected, scroll, key),

            Self::Input { value, cursor, .. } => handle_input_key(value, cursor, key),

            Self::Palette { list, .. } => handle_palette_key(list, key),

            Self::Info { body, scroll, .. } => handle_info_key(body, scroll, key),

            Self::Inspector(state) => state.handle_key(key),
        }
    }

    pub const fn confirm_choice(&mut self, confirmed: bool) -> Option<OverlayOutcome> {
        let Self::Confirm { selected, .. } = self else {
            return None;
        };
        *selected = confirmed;
        Some(OverlayOutcome::Confirmed(confirmed))
    }

    pub const fn permission_choice(&mut self, choice: PermissionChoice) -> Option<OverlayOutcome> {
        let Self::Permission {
            allow_session,
            selected,
            ..
        } = self
        else {
            return None;
        };
        if !*allow_session
            && matches!(
                choice,
                PermissionChoice::AllowSession | PermissionChoice::DenySession
            )
        {
            return None;
        }
        *selected = choice;
        Some(OverlayOutcome::Permission(choice))
    }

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
            | Self::Permission { .. }
            | Self::Input { .. }
            | Self::Info { .. }
            | Self::Inspector(_) => None,
        }
    }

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

            Self::Inspector(state) => state.move_selection(delta),

            Self::Confirm { .. }
            | Self::Permission { .. }
            | Self::Input { .. }
            | Self::Info { .. } => {}
        }
    }

    pub fn scroll_info(&self, lines: u16, up: bool) {
        match self {
            Self::Info { scroll, .. } => {
                let next = if up {
                    scroll.get().saturating_sub(lines)
                } else {
                    scroll.get().saturating_add(lines)
                };
                scroll.set(next);
            }
            Self::Confirm { scroll, .. } | Self::Permission { scroll, .. } => {
                scroll.scroll_by(lines, up);
            }
            Self::Inspector(state) => state.scroll_by(lines, up),
            _ => {}
        }
    }
}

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

fn handle_prompt_scroll_key(scroll: &PromptScroll, key: KeyEvent) -> bool {
    match (key.code, key.modifiers) {
        (KeyCode::Up, KeyModifiers::NONE) if scroll.is_scrollable() => {
            scroll.scroll_by(1, true);
            true
        }

        (KeyCode::Down, KeyModifiers::NONE) if scroll.is_scrollable() => {
            scroll.scroll_by(1, false);
            true
        }

        (KeyCode::PageUp, KeyModifiers::NONE) => {
            scroll.scroll_by(scroll.page_step(), true);
            true
        }

        (KeyCode::PageDown, KeyModifiers::NONE) => {
            scroll.scroll_by(scroll.page_step(), false);
            true
        }

        _ => false,
    }
}

fn handle_confirm_key(
    selected: &mut bool,
    scroll: &PromptScroll,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    let forbidden = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER;
    if key.modifiers.intersects(forbidden) {
        return None;
    }
    if handle_prompt_scroll_key(scroll, key) {
        return None;
    }

    match (key.code, key.modifiers) {
        (
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Tab
            | KeyCode::BackTab,
            _,
        ) => {
            *selected = !*selected;
            None
        }

        (KeyCode::Char('y' | 'Y'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            *selected = true;
            Some(OverlayOutcome::Confirmed(true))
        }

        (KeyCode::Char('n' | 'N'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            *selected = false;
            Some(OverlayOutcome::Confirmed(false))
        }

        (KeyCode::Enter, _) => Some(OverlayOutcome::Confirmed(*selected)),

        _ => None,
    }
}

fn handle_permission_key(
    allow_session: bool,
    selected: &mut PermissionChoice,
    scroll: &PromptScroll,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    let forbidden = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER;
    if key.modifiers.intersects(forbidden) {
        return None;
    }
    if handle_prompt_scroll_key(scroll, key) {
        return None;
    }

    let options = PermissionChoice::options(allow_session);
    match (key.code, key.modifiers) {
        (KeyCode::Left | KeyCode::Up | KeyCode::BackTab, _) => {
            let idx = options.iter().position(|c| c == selected).unwrap_or(0);
            *selected = options[(idx + options.len() - 1) % options.len()];
            None
        }

        (KeyCode::Right | KeyCode::Down | KeyCode::Tab, _) => {
            let idx = options.iter().position(|c| c == selected).unwrap_or(0);
            *selected = options[(idx + 1) % options.len()];
            None
        }

        (KeyCode::Char('y' | 'Y'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            *selected = PermissionChoice::AllowOnce;
            Some(OverlayOutcome::Permission(PermissionChoice::AllowOnce))
        }

        (KeyCode::Char('a' | 'A'), KeyModifiers::NONE | KeyModifiers::SHIFT) if allow_session => {
            *selected = PermissionChoice::AllowSession;
            Some(OverlayOutcome::Permission(PermissionChoice::AllowSession))
        }

        (KeyCode::Char('n' | 'N'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            *selected = PermissionChoice::DenyOnce;
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
        }

        (KeyCode::Char('d' | 'D'), KeyModifiers::NONE | KeyModifiers::SHIFT) if allow_session => {
            *selected = PermissionChoice::DenySession;
            Some(OverlayOutcome::Permission(PermissionChoice::DenySession))
        }

        (KeyCode::Enter, _) => Some(OverlayOutcome::Permission(*selected)),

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

fn handle_scroll_key(scroll: &Cell<u16>, key: KeyEvent) -> bool {
    match (key.code, key.modifiers) {
        (KeyCode::Up, KeyModifiers::NONE) => {
            scroll.set(scroll.get().saturating_sub(1));
            true
        }

        (KeyCode::Down, KeyModifiers::NONE) => {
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
    if handle_scroll_key(scroll, key) {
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

pub(crate) fn handle_text_cursor_key(
    value: &mut String,
    cursor: &mut usize,
    key: KeyEvent,
) -> bool {
    *cursor = value.floor_char_boundary((*cursor).min(value.len()));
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
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};

    use super::{
        InspectorAction, InspectorItem, InspectorState, InspectorStatus, Overlay, OverlayOutcome,
        PaletteEntry, PaletteTarget, PermissionChoice,
    };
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
    fn permission_defaults_to_allow_once_cycles_and_handles_shortcuts() {
        let mut two_option =
            Overlay::permission("Permission Required", "Allow `bash`?", false, None);
        assert_eq!(
            two_option.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowOnce))
        );
        assert_eq!(two_option.handle_key(key('a')), None);
        assert_eq!(two_option.handle_key(key('d')), None);
        assert_eq!(two_option.handle_key(key(KeyCode::Tab)), None);
        assert_eq!(
            two_option.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
        );

        let mut four_option = Overlay::permission(
            "Permission Required",
            "Allow `bash`?",
            true,
            Some("bash: cargo test".into()),
        );
        assert_eq!(
            four_option.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowOnce))
        );
        assert_eq!(four_option.handle_key(key(KeyCode::Right)), None);
        assert_eq!(
            four_option.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowSession))
        );
        assert_eq!(four_option.handle_key(key(KeyCode::Tab)), None);
        assert_eq!(
            four_option.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
        );
        assert_eq!(four_option.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            four_option.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::DenySession))
        );
        assert_eq!(four_option.handle_key(key(KeyCode::BackTab)), None);
        assert_eq!(
            four_option.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
        );

        assert_eq!(four_option.handle_key(key('s')), None);
        assert_eq!(four_option.handle_key(key('p')), None);
        assert_eq!(
            four_option.handle_key(key('y')),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowOnce))
        );
        assert_eq!(
            four_option.handle_key(key('A')),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowSession))
        );
        assert_eq!(
            four_option.handle_key(key('N')),
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
        );
        assert_eq!(
            four_option.handle_key(key('d')),
            Some(OverlayOutcome::Permission(PermissionChoice::DenySession))
        );
        assert_eq!(
            four_option.handle_key(key(KeyCode::Esc)),
            Some(OverlayOutcome::Dismissed)
        );
    }

    #[test]
    fn permission_and_confirm_scroll_without_breaking_decision_shortcuts() {
        let mut non_overflowing =
            Overlay::permission("Permission Required", "Allow `bash`?", false, None);
        assert_eq!(non_overflowing.handle_key(key(KeyCode::Down)), None);
        assert_eq!(
            non_overflowing.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
        );

        let mut permission = Overlay::permission(
            "Permission Required",
            "Long approval body",
            true,
            Some("bash: cargo test".into()),
        );
        if let Overlay::Permission { scroll, .. } = &permission {
            _ = scroll.sync_viewport(12, 4);
        }
        assert_eq!(permission.handle_key(key(KeyCode::Down)), None);
        assert_eq!(permission.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(
            &permission,
            Overlay::Permission { scroll, selected, .. }
                if scroll.offset() == 5 && *selected == PermissionChoice::AllowOnce
        ));

        permission.scroll_info(2, true);
        assert_eq!(permission.handle_key(key(KeyCode::Up)), None);
        assert!(matches!(
            &permission,
            Overlay::Permission { scroll, .. } if scroll.offset() == 2
        ));
        assert_eq!(permission.handle_key(key(KeyCode::PageUp)), None);
        assert!(matches!(
            &permission,
            Overlay::Permission { scroll, .. } if scroll.offset() == 0
        ));
        assert_eq!(
            permission.handle_key(key('y')),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowOnce))
        );
        assert_eq!(
            permission.handle_key(key('a')),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowSession))
        );
        assert_eq!(
            permission.handle_key(key('n')),
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
        );
        assert_eq!(
            permission.handle_key(key('d')),
            Some(OverlayOutcome::Permission(PermissionChoice::DenySession))
        );

        let mut confirm = Overlay::confirm("Exit Plan Mode", "Long plan summary");
        if let Overlay::Confirm { scroll, .. } = &confirm {
            _ = scroll.sync_viewport(10, 4);
        }
        assert_eq!(confirm.handle_key(key(KeyCode::Down)), None);
        assert_eq!(confirm.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(
            &confirm,
            Overlay::Confirm { scroll, selected, .. } if scroll.offset() == 5 && *selected
        ));
        confirm.scroll_info(3, true);
        assert!(matches!(
            &confirm,
            Overlay::Confirm { scroll, .. } if scroll.offset() == 2
        ));
        assert_eq!(
            confirm.handle_key(key('y')),
            Some(OverlayOutcome::Confirmed(true))
        );
        assert_eq!(
            confirm.handle_key(key('n')),
            Some(OverlayOutcome::Confirmed(false))
        );
    }

    #[test]
    fn permission_rejects_modified_confirm_and_navigation_keys() {
        let mut overlay = Overlay::permission(
            "Permission Required",
            "Allow `bash`?",
            true,
            Some("bash: cargo test".into()),
        );
        for modified in [
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::SUPER),
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Right, KeyModifiers::SUPER),
        ] {
            assert_eq!(
                overlay.handle_key(modified),
                None,
                "modified key {modified:?} must not trigger confirm action"
            );
        }

        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Permission(PermissionChoice::AllowOnce)),
            "default Allow once selection must remain untouched by rejected navigation keys"
        );
        assert_eq!(
            overlay.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT)),
            Some(OverlayOutcome::Permission(PermissionChoice::DenyOnce))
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
    fn inspector_overlay_delegates_keys_and_scroll() {
        let state = InspectorState::new(
            "Plugins",
            "No plugins",
            vec![InspectorItem {
                id: "plugin:demo".into(),
                depth: 0,
                status: InspectorStatus::Ok,
                name: "demo".into(),
                tag: None,
                summary: "ready".into(),
                details: vec!["line 1".into(), "line 2".into()],
                actions: vec![InspectorAction {
                    id: "restart",
                    key: KeyCode::Char('r'),
                    key_label: "r",
                    label: "restart",
                    requires_idle: true,
                }],
            }],
            Vec::new(),
        );
        let mut overlay = Overlay::inspector(state);

        assert_eq!(overlay.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(&overlay, Overlay::Inspector(s) if s.scroll.get() == 5));
        assert_eq!(overlay.handle_key(key(KeyCode::PageUp)), None);
        assert!(matches!(&overlay, Overlay::Inspector(s) if s.scroll.get() == 0));

        assert_eq!(
            overlay.handle_key(key('r')),
            Some(OverlayOutcome::InspectorAction {
                action_id: "restart",
                item_id: Some("plugin:demo".into()),
            })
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
