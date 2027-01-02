//! Non-blocking floating overlay primitives rendered above the input box.

use std::borrow::Cow;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;

use crate::app::TopScrollState;
use crate::input::dismiss::DismissPolicy;
#[cfg(test)]
use crate::input::inspector::{InspectorAction, InspectorItem, InspectorStatus};
use crate::input::inspector::{InspectorActionKind, InspectorState};
use crate::input::is_subsequence;
use crate::input::keymap::CommandId;
use crate::input::plain_char;
use crate::input::text_input::TextCursor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteTarget {
    /// Canonical command name without the leading `/`.
    SlashCommand(String),
    /// Text inserted into the composer without executing immediately.
    Prefill(String),
    KeyAction(CommandId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectItem {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    pub shortcut: Option<String>,
    pub group: Option<String>,
}

impl SelectItem {
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            shortcut: None,
            group: None,
        }
    }

    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn with_shortcut(mut self, shortcut: impl Into<String>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    #[must_use]
    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }
}

impl From<String> for SelectItem {
    fn from(label: String) -> Self {
        Self {
            id: label.clone(),
            label,
            description: None,
            shortcut: None,
            group: None,
        }
    }
}

impl From<&str> for SelectItem {
    fn from(label: &str) -> Self {
        Self::from(label.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpSource {
    BuiltIn,
    Plugin(String),
    Skill,
    Keybinding,
}

impl HelpSource {
    #[must_use]
    pub fn label(&self) -> Cow<'_, str> {
        match self {
            Self::BuiltIn => Cow::Borrowed("built-in"),
            Self::Plugin(plugin) => Cow::Owned(format!("plugin:{plugin}")),
            Self::Skill => Cow::Borrowed("skill"),
            Self::Keybinding => Cow::Borrowed("keybinding"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpAction {
    Prefill(String),
    RunCommand(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpEntry {
    pub name: String,
    pub source: HelpSource,
    pub description: String,
    pub usage: Option<String>,
    pub aliases: Vec<String>,
    pub shortcut: Option<String>,
    pub meta: Vec<String>,
    pub action: Option<HelpAction>,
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
        self.handle_key_with_mode(key, true, filtered_len)
    }

    /// Returns `Some(filtered_index)` on `Enter` when the filtered list is non-empty.
    ///
    /// When `filterable` is `false`, `j` and `k` navigate and typing does not edit `query`.
    pub fn handle_key_with_mode(
        &mut self,
        key: KeyEvent,
        filterable: bool,
        filtered_len: impl FnOnce(&Self) -> usize,
    ) -> Option<usize> {
        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                self.move_selection(-1, filtered_len(self));
                None
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) if !filterable => {
                self.move_selection(-1, filtered_len(self));
                None
            }

            (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                self.move_selection(1, filtered_len(self));
                None
            }
            (KeyCode::Char('j'), KeyModifiers::NONE) if !filterable => {
                self.move_selection(1, filtered_len(self));
                None
            }

            (KeyCode::Enter, KeyModifiers::NONE) => {
                let len = filtered_len(self);
                (self.selected < len).then_some(self.selected)
            }

            _ if filterable => {
                if handle_text_cursor_key(&mut self.query, &mut self.cursor, key) {
                    self.selected = 0;
                }
                None
            }

            _ => None,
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

    #[must_use]
    pub const fn from_hotkey(ch: char, allow_session: bool) -> Option<Self> {
        match ch {
            'y' | 'Y' => Some(Self::AllowOnce),
            'a' | 'A' if allow_session => Some(Self::AllowSession),
            'n' | 'N' => Some(Self::DenyOnce),
            'd' | 'D' if allow_session => Some(Self::DenySession),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    Select {
        title: String,
        list: FilterableList<SelectItem>,
        /// Read-only lines rendered below the list.
        details: Vec<String>,
        filterable: bool,
        allow_custom: bool,
        placeholder: Option<String>,
    },
    Confirm {
        title: String,
        message: String,
        /// `true` = confirm / allow, `false` = cancel / deny.
        selected: bool,
        confirm_label: String,
        cancel_label: String,
        /// Scroll offset and viewport metrics for `message`, synced during render.
        scroll: TopScrollState,
    },
    Permission {
        title: String,
        message: String,
        /// Serialized tool arguments rendered as literal inline-code lines after `message`.
        arguments: Option<String>,
        allow_session: bool,
        session_rule: Option<String>,
        selected: PermissionChoice,
        /// Scroll offset and viewport metrics for `message`, synced during render.
        scroll: TopScrollState,
    },
    Input {
        title: String,
        value: String,
        /// Byte offset within `value`.
        cursor: usize,
    },
    Help {
        title: String,
        list: FilterableList<HelpEntry>,
        command_prefix: char,
    },
    Info {
        title: String,
        body: String,
        streaming: bool,
        /// Scroll offset and viewport metrics for `body`, synced during render.
        scroll: TopScrollState,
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
    /// Free-text value submitted from [`Overlay::Select`] when `allow_custom` is `true` and no
    /// item matches.
    CustomSubmitted(String),
    Confirmed(bool),
    Permission(PermissionChoice),
    Submitted(String),
    HelpSelected(HelpAction),
    Copied(String),
    /// Non-dismissing action triggered inside [`Overlay::Inspector`].
    InspectorAction(InspectorActionKind),
    Dismissed,
}

impl Overlay {
    pub fn select(title: impl Into<String>, items: Vec<String>) -> Self {
        Self::select_with_selected(title, items, 0)
    }

    pub fn select_items(title: impl Into<String>, items: Vec<SelectItem>) -> Self {
        Self::select_with_options(title, items, None, false)
    }

    pub fn select_with_options(
        title: impl Into<String>,
        items: Vec<SelectItem>,
        placeholder: Option<String>,
        allow_custom: bool,
    ) -> Self {
        Self::Select {
            title: title.into(),
            list: FilterableList::new(items),
            details: Vec::new(),
            filterable: true,
            allow_custom,
            placeholder,
        }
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
        Self::select_inner(title, items, selected, details, true)
    }

    pub fn select_non_filterable(
        title: impl Into<String>,
        items: Vec<String>,
        selected: usize,
        details: Vec<String>,
    ) -> Self {
        Self::select_inner(title, items, selected, details, false)
    }

    fn select_inner(
        title: impl Into<String>,
        items: Vec<String>,
        selected: usize,
        details: Vec<String>,
        filterable: bool,
    ) -> Self {
        let mut list = FilterableList::new(items.into_iter().map(SelectItem::from).collect());
        if !list.items.is_empty() {
            list.selected = selected.min(list.items.len() - 1);
        }
        Self::Select {
            title: title.into(),
            list,
            details,
            filterable,
            allow_custom: false,
            placeholder: None,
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
            scroll: TopScrollState::new(),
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
            scroll: TopScrollState::new(),
        }
    }

    /// Defaults to `PermissionChoice::AllowOnce`.
    pub fn permission(
        title: impl Into<String>,
        message: impl Into<String>,
        allow_session: bool,
        session_rule: Option<String>,
    ) -> Self {
        Self::permission_with_arguments(title, message, None, allow_session, session_rule)
    }

    /// Defaults to `PermissionChoice::AllowOnce` and renders `arguments` as literal inline code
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
            allow_session,
            session_rule,
            selected: PermissionChoice::AllowOnce,
            scroll: TopScrollState::new(),
        }
    }

    pub fn input(title: impl Into<String>) -> Self {
        Self::Input {
            title: title.into(),
            value: String::new(),
            cursor: 0,
        }
    }

    pub fn help(
        title: impl Into<String>,
        entries: Vec<HelpEntry>,
        initial_query: Option<&str>,
        command_prefix: char,
    ) -> Self {
        let mut list = FilterableList::new(entries);
        if let Some(query) = initial_query {
            let trimmed = query.trim();
            if !trimmed.is_empty() {
                trimmed.clone_into(&mut list.query);
                list.cursor = list.query.len();
            }
        }
        Self::Help {
            title: title.into(),
            list,
            command_prefix,
        }
    }

    pub fn info(title: impl Into<String>, body: impl Into<String>, streaming: bool) -> Self {
        Self::Info {
            title: title.into(),
            body: body.into(),
            streaming,
            scroll: TopScrollState::new(),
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
        filter_select_items_indexed(&list.items, &list.query)
            .into_iter()
            .map(|(_, item)| item.label.as_str())
            .collect()
    }

    pub fn filtered_select_items(&self) -> Vec<&SelectItem> {
        let Self::Select { list, .. } = self else {
            return Vec::new();
        };
        filter_select_items_indexed(&list.items, &list.query)
            .into_iter()
            .map(|(_, item)| item)
            .collect()
    }

    /// Returns the unfiltered index of the currently highlighted row in [`Self::Select`].
    #[must_use]
    pub fn selected_unfiltered_index(&self) -> Option<usize> {
        let Self::Select { list, .. } = self else {
            return None;
        };
        let filtered = filter_select_items_indexed(&list.items, &list.query);
        filtered.get(list.selected).map(|&(idx, _)| idx)
    }

    pub fn filtered_help_entries(&self) -> Vec<&HelpEntry> {
        let Self::Help {
            list,
            command_prefix,
            ..
        } = self
        else {
            return Vec::new();
        };
        filter_help_entries(&list.items, &list.query, *command_prefix)
    }

    #[must_use]
    pub const fn dismiss_policy(&self) -> DismissPolicy {
        match self {
            Self::Info { .. }
            | Self::Inspector(_)
            | Self::Select {
                filterable: false, ..
            } => DismissPolicy::EscOrQ,
            Self::Select {
                filterable: true, ..
            }
            | Self::Confirm { .. }
            | Self::Permission { .. }
            | Self::Input { .. }
            | Self::Help { .. } => DismissPolicy::EscOnly,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<OverlayOutcome> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if self.dismiss_policy().matches(key) {
            return Some(OverlayOutcome::Dismissed);
        }

        match self {
            Self::Select {
                list,
                filterable,
                allow_custom,
                ..
            } => handle_select_key(list, *filterable, *allow_custom, key),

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

            Self::Help {
                list,
                command_prefix,
                ..
            } => handle_help_key(list, *command_prefix, key),

            Self::Info { body, scroll, .. } => handle_info_key(body, scroll, key),

            Self::Inspector(state) => state.handle_key(key),
        }
    }

    #[must_use]
    pub const fn is_decision_char(&self, ch: char) -> bool {
        match self {
            Self::Confirm { .. } => confirm_from_hotkey(ch).is_some(),
            Self::Permission { allow_session, .. } => {
                PermissionChoice::from_hotkey(ch, *allow_session).is_some()
            }
            _ => false,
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
                let filtered = filter_select_items_indexed(&list.items, &list.query);
                let &(index, item) = filtered.get(filtered_idx)?;
                list.selected = filtered_idx;
                Some(OverlayOutcome::Selected {
                    index,
                    value: item.label.clone(),
                })
            }

            Self::Help {
                list,
                command_prefix,
                ..
            } => {
                let filtered = filter_help_entries(&list.items, &list.query, *command_prefix);
                let entry = filtered.get(filtered_idx)?;
                list.selected = filtered_idx;
                entry.action.clone().map(OverlayOutcome::HelpSelected)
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
                let len = filter_select_items_indexed(&list.items, &list.query).len();
                list.move_selection(delta, len);
            }

            Self::Help {
                list,
                command_prefix,
                ..
            } => {
                let len = filter_help_entries(&list.items, &list.query, *command_prefix).len();
                list.move_selection(delta, len);
            }

            Self::Inspector(state) => state.move_selection(delta),

            Self::Confirm { .. }
            | Self::Permission { .. }
            | Self::Input { .. }
            | Self::Info { .. } => {}
        }
    }

    pub fn scroll(&self, lines: u16, up: bool) {
        match self {
            Self::Confirm { scroll, .. }
            | Self::Permission { scroll, .. }
            | Self::Info { scroll, .. } => scroll.scroll_by(lines, up),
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

fn filter_select_items_indexed<'a>(
    items: &'a [SelectItem],
    filter: &str,
) -> Vec<(usize, &'a SelectItem)> {
    if filter.is_empty() {
        return items.iter().enumerate().collect();
    }
    let needle = filter.to_lowercase();
    let query_bare = needle.strip_prefix('/').unwrap_or(&needle);
    let slash_prefixed = needle.starts_with('/');
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            let label_lower = item.label.to_lowercase();
            if label_lower.contains(&needle) {
                return true;
            }
            let structured =
                item.description.is_some() || item.shortcut.is_some() || item.group.is_some();
            if structured {
                if !query_bare.is_empty() && (!slash_prefixed || label_lower.starts_with('/')) {
                    let bare_label = label_lower.strip_prefix('/').unwrap_or(&label_lower);
                    if is_subsequence(bare_label, query_bare) {
                        return true;
                    }
                }
                if item
                    .description
                    .as_deref()
                    .is_some_and(|d| d.to_lowercase().contains(&needle))
                    || item
                        .shortcut
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&needle))
                    || item
                        .group
                        .as_deref()
                        .is_some_and(|g| g.to_lowercase().contains(&needle))
                {
                    return true;
                }
            }
            false
        })
        .collect()
}

fn handle_select_key(
    list: &mut FilterableList<SelectItem>,
    filterable: bool,
    allow_custom: bool,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    if matches!(
        (key.code, key.modifiers),
        (KeyCode::Char('r'), KeyModifiers::CONTROL)
    ) {
        let len = filter_select_items_indexed(&list.items, &list.query).len();
        list.cycle_next(len);
        return None;
    }

    if matches!(
        (key.code, key.modifiers),
        (KeyCode::Enter, KeyModifiers::NONE)
    ) && allow_custom
        && filter_select_items_indexed(&list.items, &list.query).is_empty()
    {
        let custom = list.query.trim();
        if !custom.is_empty() {
            return Some(OverlayOutcome::CustomSubmitted(custom.to_owned()));
        }
        return None;
    }

    let chosen = list.handle_key_with_mode(key, filterable, |l| {
        if filterable {
            filter_select_items_indexed(&l.items, &l.query).len()
        } else {
            l.items.len()
        }
    })?;
    let filtered = filter_select_items_indexed(&list.items, &list.query);
    let &(index, item) = filtered.get(chosen)?;
    Some(OverlayOutcome::Selected {
        index,
        value: item.label.clone(),
    })
}

fn handle_prompt_scroll_key(scroll: &TopScrollState, key: KeyEvent) -> bool {
    let page_step = match scroll.viewport_height() {
        0 => scroll.page_scroll_step(),
        height => height,
    };
    match (key.code, key.modifiers) {
        (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) if scroll.is_scrollable() => {
            scroll.scroll_by(1, true);
            true
        }

        (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) if scroll.is_scrollable() => {
            scroll.scroll_by(1, false);
            true
        }

        (KeyCode::PageUp, KeyModifiers::NONE) => {
            scroll.scroll_by(page_step, true);
            true
        }

        (KeyCode::PageDown, KeyModifiers::NONE) => {
            scroll.scroll_by(page_step, false);
            true
        }

        _ => false,
    }
}

fn handle_confirm_key(
    selected: &mut bool,
    scroll: &TopScrollState,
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

        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            let confirmed = confirm_from_hotkey(ch)?;
            *selected = confirmed;
            Some(OverlayOutcome::Confirmed(confirmed))
        }

        (KeyCode::Enter, KeyModifiers::NONE) => Some(OverlayOutcome::Confirmed(*selected)),

        _ => None,
    }
}

const fn confirm_from_hotkey(ch: char) -> Option<bool> {
    match ch {
        'y' | 'Y' => Some(true),
        'n' | 'N' => Some(false),
        _ => None,
    }
}

fn handle_permission_key(
    allow_session: bool,
    selected: &mut PermissionChoice,
    scroll: &TopScrollState,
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

        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
            let choice = PermissionChoice::from_hotkey(ch, allow_session)?;
            *selected = choice;
            Some(OverlayOutcome::Permission(choice))
        }

        (KeyCode::Enter, KeyModifiers::NONE) => Some(OverlayOutcome::Permission(*selected)),

        _ => None,
    }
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

fn handle_help_key(
    list: &mut FilterableList<HelpEntry>,
    command_prefix: char,
    key: KeyEvent,
) -> Option<OverlayOutcome> {
    let chosen = list.handle_key(key, |l| {
        filter_help_entries(&l.items, &l.query, command_prefix).len()
    })?;
    let filtered = filter_help_entries(&list.items, &list.query, command_prefix);
    let entry = filtered.get(chosen)?;
    entry.action.clone().map(OverlayOutcome::HelpSelected)
}

fn filter_help_entries<'a>(
    entries: &'a [HelpEntry],
    query: &str,
    command_prefix: char,
) -> Vec<&'a HelpEntry> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return entries.iter().collect();
    }
    let needle = trimmed.to_lowercase();
    let prefix_lower = command_prefix.to_lowercase().to_string();
    let query_bare = needle.strip_prefix(&prefix_lower).unwrap_or(&needle);
    let has_prefix = needle.starts_with(&prefix_lower);
    let mut matched: Vec<(u8, &'a HelpEntry)> = entries
        .iter()
        .filter_map(|entry| {
            help_match_tier(entry, &needle, query_bare, &prefix_lower, has_prefix)
                .map(|tier| (tier, entry))
        })
        .collect();
    matched.sort_by_key(|&(tier, _)| tier);
    matched.into_iter().map(|(_, entry)| entry).collect()
}

fn help_match_tier(
    entry: &HelpEntry,
    needle: &str,
    query_bare: &str,
    prefix_lower: &str,
    has_prefix: bool,
) -> Option<u8> {
    let name_lower = entry.name.to_lowercase();
    let name_bare = name_lower.strip_prefix(prefix_lower).unwrap_or(&name_lower);

    if name_lower == needle
        || (!query_bare.is_empty()
            && (!has_prefix || name_lower.starts_with(prefix_lower))
            && name_bare == query_bare)
        || entry.aliases.iter().any(|alias| {
            let alias_lower = alias.to_lowercase();
            let alias_bare = alias_lower
                .strip_prefix(prefix_lower)
                .unwrap_or(&alias_lower);
            alias_lower == needle || (!query_bare.is_empty() && alias_bare == query_bare)
        })
    {
        return Some(0);
    }

    let source_label_lower = entry.source.label().to_lowercase();
    if !has_prefix {
        let source_exact = source_label_lower == needle
            || matches!(&entry.source, HelpSource::Plugin(plugin) if plugin.eq_ignore_ascii_case(needle));
        let kind_exact = matches!(
            (&entry.source, needle),
            (
                HelpSource::BuiltIn,
                "builtin" | "built-in" | "builtins" | "command" | "commands"
            ) | (HelpSource::Plugin(_), "plugin" | "plugins")
                | (HelpSource::Skill, "skill" | "skills")
                | (
                    HelpSource::Keybinding,
                    "key"
                        | "keys"
                        | "keybind"
                        | "keybinds"
                        | "keybinding"
                        | "keybindings"
                        | "shortcut"
                        | "shortcuts"
                )
        );
        if source_exact || kind_exact {
            return Some(1);
        }
    }

    if name_lower.starts_with(needle)
        || (!query_bare.is_empty()
            && (!has_prefix || name_lower.starts_with(prefix_lower))
            && (name_bare.starts_with(query_bare) || is_subsequence(name_bare, query_bare)))
    {
        return Some(2);
    }

    let matches_secondary = name_lower.contains(needle)
        || entry
            .aliases
            .iter()
            .any(|alias| alias.to_lowercase().contains(needle))
        || source_label_lower.contains(needle)
        || entry
            .shortcut
            .as_deref()
            .is_some_and(|shortcut| shortcut.to_lowercase().contains(needle))
        || entry
            .usage
            .as_deref()
            .is_some_and(|usage| usage.to_lowercase().contains(needle))
        || entry.description.to_lowercase().contains(needle);

    matches_secondary.then_some(3)
}

fn handle_info_key(body: &str, scroll: &TopScrollState, key: KeyEvent) -> Option<OverlayOutcome> {
    if scroll.handle_scroll_key(key) {
        return None;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char('c' | 'y'), KeyModifiers::NONE) => {
            (!body.is_empty()).then(|| OverlayOutcome::Copied(body.to_owned()))
        }

        (KeyCode::Enter, KeyModifiers::NONE) => Some(OverlayOutcome::Dismissed),

        _ => None,
    }
}

pub(crate) const fn is_text_cursor_edit_key(key: KeyEvent) -> bool {
    matches!(
        (key.code, key.modifiers),
        (
            KeyCode::Backspace | KeyCode::Delete,
            KeyModifiers::NONE | KeyModifiers::CONTROL
        ) | (KeyCode::Backspace | KeyCode::Char('d'), KeyModifiers::ALT)
            | (
                KeyCode::Char('h' | 'd' | 'u' | 'k' | 'w'),
                KeyModifiers::CONTROL
            )
    )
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
        HelpAction, HelpEntry, HelpSource, InspectorAction, InspectorActionKind, InspectorItem,
        InspectorState, InspectorStatus, Overlay, OverlayOutcome, PermissionChoice, SelectItem,
    };
    use crate::input::dismiss::DismissPolicy;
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
            _ = scroll.record_viewport(4, 12);
        }
        assert_eq!(permission.handle_key(key(KeyCode::Down)), None);
        assert_eq!(permission.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(
            &permission,
            Overlay::Permission { scroll, selected, .. }
                if scroll.offset() == 5 && *selected == PermissionChoice::AllowOnce
        ));

        permission.scroll(2, true);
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
            _ = scroll.record_viewport(4, 10);
        }
        assert_eq!(confirm.handle_key(key(KeyCode::Down)), None);
        assert_eq!(confirm.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(
            &confirm,
            Overlay::Confirm { scroll, selected, .. } if scroll.offset() == 5 && *selected
        ));
        confirm.scroll(3, true);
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
    fn structured_select_filters_navigates_and_supports_custom_values() {
        let items = vec![
            SelectItem::new("cmd:help", "/help")
                .with_description("Show available slash commands and keybindings")
                .with_group("Commands"),
            SelectItem::new("act:toggle-expand", "toggle-expand")
                .with_description("Toggle expanded thinking and tool output")
                .with_shortcut("Ctrl+O")
                .with_group("Actions"),
            SelectItem::new("act:clear-screen", "clear-screen")
                .with_description("Clear screen (keep recent turns)")
                .with_shortcut("Ctrl+L")
                .with_group("Actions"),
        ];

        let mut overlay = Overlay::select_items("Command Palette", items.clone());
        assert_eq!(overlay.filtered_select_items().len(), 3);

        assert_eq!(overlay.handle_key(key(KeyCode::Down)), None);
        assert_eq!(overlay.handle_key(ctrl('n')), None);
        assert_eq!(overlay.handle_key(ctrl('p')), None);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 1,
                value: "toggle-expand".into(),
            })
        );

        for ch in "ctrl+l".chars() {
            overlay.handle_key(key(ch));
        }
        assert_eq!(overlay.filtered_select_items().len(), 1);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 2,
                value: "clear-screen".into(),
            })
        );

        assert_eq!(
            overlay.handle_key(key(KeyCode::Esc)),
            Some(OverlayOutcome::Dismissed)
        );

        let mut custom = Overlay::select_with_options(
            "Pick or type",
            items,
            Some("Filter or enter custom...".into()),
            true,
        );
        for ch in "brand-new".chars() {
            custom.handle_key(key(ch));
        }
        assert_eq!(custom.filtered_select_items(), [] as [&SelectItem; 0]);
        assert_eq!(
            custom.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::CustomSubmitted("brand-new".into()))
        );
    }

    #[test]
    fn structured_select_matches_plugin_commands_by_suffix_slash_prefix_and_fuzzy_query() {
        let items = vec![
            SelectItem::new("cmd:ox-plugin-stats:stats", "/ox-plugin-stats:stats")
                .with_description("Usage statistics"),
            SelectItem::new("cmd:alpha:deploy", "/alpha:deploy").with_description("Alpha deploy"),
            SelectItem::new("act:clear-screen", "clear-screen")
                .with_description("Clear screen")
                .with_shortcut("Ctrl+L"),
        ];

        for query in ["/stats", "/sta", "stats", "sts", "ox-plugin-stats"] {
            let mut overlay = Overlay::select_items("Command Palette", items.clone());
            for ch in query.chars() {
                overlay.handle_key(key(ch));
            }
            let filtered = overlay.filtered_select_items();
            assert!(
                filtered.iter().any(|e| e.label == "/ox-plugin-stats:stats"),
                "query `{query}` should match `/ox-plugin-stats:stats`"
            );
            if query.starts_with('/') {
                assert!(
                    !filtered.iter().any(|e| e.label == "clear-screen"),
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
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.offset() == 11));

        assert_eq!(overlay.handle_key(key(KeyCode::Up)), None);
        assert_eq!(overlay.handle_key(key(KeyCode::PageUp)), None);
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.offset() == 0));

        assert_eq!(overlay.handle_key(key(KeyCode::Up)), None);
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.offset() == 0));

        if let Overlay::Info { scroll, .. } = &overlay {
            _ = scroll.record_viewport(8, 20);
        }
        assert_eq!(overlay.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.offset() == 6));
        assert_eq!(overlay.handle_key(key(KeyCode::PageUp)), None);
        assert!(matches!(&overlay, Overlay::Info { scroll, .. } if scroll.offset() == 0));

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
                    kind: InspectorActionKind::ReloadPlugin("demo".into()),
                    key: KeyCode::Char('r'),
                    key_label: "r",
                    label: "restart",
                }],
            }],
            Vec::new(),
        );
        let mut overlay = Overlay::inspector(state);

        assert_eq!(overlay.handle_key(key(KeyCode::PageDown)), None);
        assert!(matches!(&overlay, Overlay::Inspector(s) if s.scroll.offset() == 10));
        assert_eq!(overlay.handle_key(key(KeyCode::PageUp)), None);
        assert!(matches!(&overlay, Overlay::Inspector(s) if s.scroll.offset() == 0));

        assert_eq!(
            overlay.handle_key(key('r')),
            Some(OverlayOutcome::InspectorAction(
                InspectorActionKind::ReloadPlugin("demo".into())
            ))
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

    #[test]
    fn dismiss_policy_matrix_matches_overlay_variants_and_non_filterable_select() {
        let mut cases = [
            (
                "info",
                Overlay::info("Info", "body", false),
                DismissPolicy::EscOrQ,
                true,
            ),
            (
                "inspector",
                Overlay::inspector(InspectorState::new(
                    "Doctor",
                    "empty",
                    Vec::new(),
                    Vec::new(),
                )),
                DismissPolicy::EscOrQ,
                true,
            ),
            (
                "select_non_filterable",
                Overlay::select_non_filterable(
                    "Session Mode",
                    vec!["Manual".into(), "Plan".into()],
                    0,
                    Vec::new(),
                ),
                DismissPolicy::EscOrQ,
                true,
            ),
            (
                "select_filterable",
                Overlay::select("Model", vec!["alpha".into(), "beta".into()]),
                DismissPolicy::EscOnly,
                false,
            ),
            (
                "select_structured",
                Overlay::select_items("Palette", Vec::new()),
                DismissPolicy::EscOnly,
                false,
            ),
            (
                "input",
                Overlay::input("Rename"),
                DismissPolicy::EscOnly,
                false,
            ),
            (
                "confirm",
                Overlay::confirm("Confirm", "Proceed?"),
                DismissPolicy::EscOnly,
                false,
            ),
            (
                "permission",
                Overlay::permission("Permission", "Allow?", false, None),
                DismissPolicy::EscOnly,
                false,
            ),
        ];

        for (name, overlay, expected_policy, q_dismisses) in &mut cases {
            assert_eq!(overlay.dismiss_policy(), *expected_policy, "case `{name}`");

            let q_outcome = overlay.handle_key(key('q'));
            if *q_dismisses {
                assert_eq!(
                    q_outcome,
                    Some(OverlayOutcome::Dismissed),
                    "case `{name}` q"
                );
            } else {
                assert_ne!(
                    q_outcome,
                    Some(OverlayOutcome::Dismissed),
                    "case `{name}` q"
                );
            }

            assert_eq!(
                overlay.handle_key(key(KeyCode::Esc)),
                Some(OverlayOutcome::Dismissed),
                "case `{name}` Esc"
            );
        }
    }

    #[test]
    fn non_filterable_select_handles_navigation_bounds_and_empty_items() {
        let mut mode_picker = Overlay::select_non_filterable(
            "Session Mode",
            vec!["Manual".into(), "Plan".into(), "Auto".into()],
            99,
            Vec::new(),
        );
        assert_eq!(mode_picker.handle_key(key('z')), None);
        assert_eq!(mode_picker.filtered_items(), vec!["Manual", "Plan", "Auto"]);
        // Initial out-of-bounds `selected = 99` clamps to index 2 ("Auto"), and moving down clamps.
        assert_eq!(mode_picker.handle_key(key('j')), None);
        assert_eq!(mode_picker.handle_key(ctrl('n')), None);
        assert_eq!(
            mode_picker.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 2,
                value: "Auto".into(),
            })
        );
        // Move up with `k` and `Ctrl+p` and clamp at top bound 0.
        assert_eq!(mode_picker.handle_key(key('k')), None);
        assert_eq!(mode_picker.handle_key(ctrl('p')), None);
        assert_eq!(mode_picker.handle_key(key('k')), None);
        assert_eq!(
            mode_picker.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 0,
                value: "Manual".into(),
            })
        );
        assert_eq!(mode_picker.handle_key(key('j')), None);
        assert_eq!(
            mode_picker.handle_key(key(KeyCode::Enter)),
            Some(OverlayOutcome::Selected {
                index: 1,
                value: "Plan".into(),
            })
        );

        let mut empty_picker = Overlay::select_non_filterable("Empty", Vec::new(), 3, Vec::new());
        assert_eq!(empty_picker.handle_key(key('j')), None);
        assert_eq!(empty_picker.handle_key(key('k')), None);
        assert_eq!(empty_picker.handle_key(key(KeyCode::Enter)), None);
        assert_eq!(
            empty_picker.handle_key(key('q')),
            Some(OverlayOutcome::Dismissed)
        );
    }

    #[test]
    fn help_overlay_tiered_matching_handles_prefixes_aliases_sources_and_secondary_fields() {
        let sample_entries = |prefix: char| {
            vec![
                HelpEntry {
                    name: format!("{prefix}quit"),
                    source: HelpSource::BuiltIn,
                    description: "Exit the TUI".into(),
                    usage: None,
                    aliases: vec![format!("{prefix}exit"), format!("{prefix}q")],
                    shortcut: None,
                    meta: Vec::new(),
                    action: Some(HelpAction::RunCommand("quit".into())),
                },
                HelpEntry {
                    name: format!("{prefix}skill-helper"),
                    source: HelpSource::BuiltIn,
                    description: "Inspect skill cache".into(),
                    usage: Some("[--refresh]".into()),
                    aliases: Vec::new(),
                    shortcut: None,
                    meta: Vec::new(),
                    action: Some(HelpAction::Prefill(format!("{prefix}skill-helper "))),
                },
                HelpEntry {
                    name: format!("{prefix}stats:report"),
                    source: HelpSource::Plugin("stats".into()),
                    description: "Render usage report".into(),
                    usage: Some("[range]".into()),
                    aliases: Vec::new(),
                    shortcut: None,
                    meta: Vec::new(),
                    action: Some(HelpAction::Prefill(format!("{prefix}stats:report "))),
                },
                HelpEntry {
                    name: format!("{prefix}review"),
                    source: HelpSource::Skill,
                    description: "Review changes".into(),
                    usage: None,
                    aliases: Vec::new(),
                    shortcut: None,
                    meta: Vec::new(),
                    action: Some(HelpAction::Prefill(format!("{prefix}review "))),
                },
                HelpEntry {
                    name: "open-editor".into(),
                    source: HelpSource::Keybinding,
                    description: "Open input in external editor".into(),
                    usage: None,
                    aliases: Vec::new(),
                    shortcut: Some("Ctrl+G".into()),
                    meta: Vec::new(),
                    action: None,
                },
            ]
        };

        let cases = [
            ('/', "q", vec!["/quit"]),
            ('/', "/exit", vec!["/quit"]),
            ('/', "skill", vec!["/review", "/skill-helper"]),
            ('/', "stats", vec!["/stats:report"]),
            ('/', "plugin:stats", vec!["/stats:report"]),
            ('/', "Ctrl+G", vec!["open-editor"]),
            ('/', "--refresh", vec!["/skill-helper"]),
            (':', ":exit", vec![":quit"]),
            (':', "quit", vec![":quit"]),
            (':', ":skill", vec![":skill-helper"]),
        ];

        for (prefix, query, expected) in cases {
            let overlay = Overlay::help("Help", sample_entries(prefix), Some(query), prefix);
            let names: Vec<&str> = overlay
                .filtered_help_entries()
                .into_iter()
                .map(|entry| entry.name.as_str())
                .collect();
            assert_eq!(names, expected, "prefix={prefix:?} query={query:?}");
        }
    }
}
