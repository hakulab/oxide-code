//! Generic selectable, expandable status and diagnostic inspector overlay state.

use std::cell::Cell;
use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::overlay::{OverlayOutcome, clamp_move};
use crate::app::TopScrollState;

/// Stable identifier for an inspector row that survives live refreshes.
///
/// Examples: `"plugin:ox-plugin-mcp"`, `"service:ox-plugin-mcp:github"`, `"doctor:config"`.
pub type InspectorItemId = String;

/// Semantic health or progress state controlling row icon and styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorStatus {
    /// Item is healthy or passed.
    Ok,
    /// Item is degraded or has warnings.
    Warn,
    /// Item failed or is unavailable.
    Error,
    /// Item is configured but inactive.
    Inactive,
    /// Item has an active background operation and renders an animated spinner.
    Pending,
}

/// Semantic action triggered from an [`InspectorState`] overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorActionKind {
    CopySelected,
    ReloadAllPlugins,
    ReloadPlugin(String),
    RestartPluginService { plugin: String, service: String },
    RerunDoctor,
}

impl InspectorActionKind {
    /// Returns the warning message displayed when this action requires an idle agent, or `None`
    /// when it may run while busy.
    #[must_use]
    pub const fn busy_message(&self) -> Option<&'static str> {
        match self {
            Self::ReloadAllPlugins => Some("Cannot reload plugins while the agent is busy."),
            Self::ReloadPlugin(_) => Some("Cannot restart plugins while the agent is busy."),
            Self::RestartPluginService { .. } => {
                Some("Cannot restart plugin services while the agent is busy.")
            }
            Self::CopySelected | Self::RerunDoctor => None,
        }
    }
}

/// Declarative action advertised by an individual [`InspectorItem`] or globally by
/// [`InspectorState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorAction {
    /// Typed action returned in [`OverlayOutcome::InspectorAction`].
    pub kind: InspectorActionKind,
    /// Single-key trigger.
    pub key: KeyCode,
    /// Short key label shown in the footer bar.
    pub key_label: &'static str,
    /// Verb label shown in the footer bar.
    pub label: &'static str,
}

/// A single selectable row in an [`InspectorState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorItem {
    /// Stable ID used to preserve selection and expanded state across live updates.
    pub id: InspectorItemId,
    /// Nesting level (`0` for top-level items).
    pub depth: u8,
    /// Semantic status controlling icon and color.
    pub status: InspectorStatus,
    /// Primary display name.
    pub name: String,
    /// Optional muted metadata tag rendered after [`Self::name`].
    pub tag: Option<String>,
    /// Single-line compact summary rendered on the right of the row.
    pub summary: String,
    /// Full multi-line detail lines shown when expanded. Empty means the row is not expandable.
    pub details: Vec<String>,
    /// Optional per-item actions available when this row is selected.
    pub actions: Vec<InspectorAction>,
}

/// Mutable UI state owned by [`super::overlay::Overlay::Inspector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorState {
    /// Heading shown in the overlay border.
    pub title: String,
    /// Optional banner row shown above the list.
    pub banner: Option<(InspectorStatus, String)>,
    /// Empty-state message shown when [`Self::items`] is empty and [`Self::banner`] is `None`.
    pub empty_label: String,
    /// Current ordered rows.
    pub items: Vec<InspectorItem>,
    /// Global actions always available regardless of selection.
    pub global_actions: Vec<InspectorAction>,
    /// Selected item ID, preserved across live refreshes.
    pub selected_id: Option<InspectorItemId>,
    /// Set of expanded item IDs.
    pub expanded: BTreeSet<InspectorItemId>,
    /// Vertical scroll offset in rendered lines, clamped during render.
    pub scroll: TopScrollState,
    /// When `true`, render auto-scrolls the viewport to keep the selected row visible and resets
    /// this flag to `false`.
    pub follow_selection: Cell<bool>,
}

impl InspectorState {
    /// Creates a new [`InspectorState`], auto-focusing the first `Error` or `Warn` item or index
    /// `0`.
    #[must_use]
    pub fn new(
        title: impl Into<String>,
        empty_label: impl Into<String>,
        items: Vec<InspectorItem>,
        global_actions: Vec<InspectorAction>,
    ) -> Self {
        let selected_id = pick_initial_selection(&items);
        Self {
            title: title.into(),
            banner: None,
            empty_label: empty_label.into(),
            items,
            global_actions,
            selected_id,
            expanded: BTreeSet::new(),
            scroll: TopScrollState::new(),
            follow_selection: Cell::new(true),
        }
    }

    /// Attaches an optional status banner rendered above the item list.
    #[must_use]
    pub fn with_banner(mut self, banner: Option<(InspectorStatus, String)>) -> Self {
        self.banner = banner;
        self
    }

    /// Returns the selected item's zero-based index when [`Self::items`] is non-empty.
    #[must_use]
    pub fn selected_index(&self) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        if let Some(id) = self.selected_id.as_deref()
            && let Some(idx) = self.items.iter().position(|item| item.id == id)
        {
            return Some(idx);
        }
        Some(0)
    }

    /// Returns the currently selected item, if any.
    #[must_use]
    pub fn selected_item(&self) -> Option<&InspectorItem> {
        self.selected_index().and_then(|idx| self.items.get(idx))
    }

    /// Returns `true` if `id` is currently expanded.
    #[must_use]
    pub fn is_expanded(&self, id: &str) -> bool {
        self.expanded.contains(id)
    }

    /// Replaces [`Self::items`] and [`Self::banner`] while preserving selection by ID and
    /// [`Self::expanded`] IDs, clamping to the previous index if the selected item disappeared.
    pub fn update_items(
        &mut self,
        items: Vec<InspectorItem>,
        banner: Option<(InspectorStatus, String)>,
    ) {
        let prev_idx = self.selected_index();
        self.banner = banner;
        self.items = items;

        if let Some(id) = self.selected_id.as_deref()
            && self.items.iter().any(|item| item.id == id)
        {
            return;
        }

        if self.items.is_empty() {
            self.selected_id = None;
        } else if let Some(prev) = prev_idx {
            let clamped = prev.min(self.items.len() - 1);
            self.selected_id = Some(self.items[clamped].id.clone());
            self.follow_selection.set(true);
        } else {
            self.selected_id = pick_initial_selection(&self.items);
            self.follow_selection.set(true);
        }
    }

    /// Selects the item at `idx` if in bounds, enabling viewport auto-scroll.
    pub fn select_index(&mut self, idx: usize) -> bool {
        let Some(item) = self.items.get(idx) else {
            return false;
        };
        self.selected_id = Some(item.id.clone());
        self.follow_selection.set(true);
        true
    }

    /// Handles a click on `idx`, selecting it or toggling expansion if already selected.
    pub fn click_row(&mut self, idx: usize) {
        if self.selected_index() == Some(idx) {
            _ = self.toggle_expand_selected();
        } else {
            _ = self.select_index(idx);
        }
    }

    /// Moves selection by `delta`, clamping to valid bounds.
    pub fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let current = self.selected_index().unwrap_or(0);
        let next = clamp_move(current, delta, self.items.len());
        self.selected_id = Some(self.items[next].id.clone());
        self.follow_selection.set(true);
    }

    /// Toggles expansion of the selected item if it has detail lines.
    pub fn toggle_expand_selected(&mut self) -> bool {
        let Some(item) = self.selected_item() else {
            return false;
        };
        if item.details.is_empty() {
            return false;
        }
        let id = item.id.clone();
        if !self.expanded.remove(&id) {
            _ = self.expanded.insert(id);
        }
        self.follow_selection.set(true);
        true
    }

    /// Expands the selected item if it has detail lines and is currently collapsed.
    pub fn expand_selected(&mut self) -> bool {
        let Some(item) = self.selected_item() else {
            return false;
        };
        if item.details.is_empty() {
            return false;
        }
        let inserted = self.expanded.insert(item.id.clone());
        if inserted {
            self.follow_selection.set(true);
        }
        inserted
    }

    /// Collapses the selected item if expanded. Otherwise, if nested (`depth > 0`), jumps selection
    /// to its parent item.
    pub fn collapse_or_parent(&mut self) -> bool {
        let Some(idx) = self.selected_index() else {
            return false;
        };
        let item = &self.items[idx];
        if self.expanded.remove(&item.id) {
            self.follow_selection.set(true);
            return true;
        }
        if item.depth > 0 {
            let target_depth = item.depth;
            if let Some(parent_idx) = self.items[..idx]
                .iter()
                .rposition(|candidate| candidate.depth < target_depth)
            {
                self.selected_id = Some(self.items[parent_idx].id.clone());
                self.follow_selection.set(true);
                return true;
            }
        }
        false
    }

    /// Scrolls the viewport vertically by `lines` without moving selection.
    pub fn scroll_by(&self, lines: u16, up: bool) {
        self.follow_selection.set(false);
        self.scroll.scroll_by(lines, up);
    }

    /// Formats the selected item's name, summary, and full details for clipboard copying.
    #[must_use]
    pub fn format_selected_copy_text(&self) -> Option<String> {
        let item = self.selected_item()?;
        let mut out = item.name.clone();
        if let Some(tag) = item.tag.as_deref() {
            out.push(' ');
            out.push_str(tag);
        }
        if !item.summary.is_empty() {
            out.push_str(": ");
            out.push_str(&item.summary);
        }
        if !item.details.is_empty() {
            out.push('\n');
            out.push_str(&item.details.join("\n"));
        }
        Some(out)
    }

    /// Handles a key press while this inspector overlay is active.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<OverlayOutcome> {
        match (key.code, key.modifiers) {
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.move_selection(-1);
                return None;
            }

            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.move_selection(1);
                return None;
            }

            (KeyCode::PageUp, KeyModifiers::NONE) => {
                self.scroll_by(self.scroll.page_scroll_step(), true);
                return None;
            }

            (KeyCode::PageDown, KeyModifiers::NONE) => {
                self.scroll_by(self.scroll.page_scroll_step(), false);
                return None;
            }

            (KeyCode::Enter | KeyCode::Char(' '), KeyModifiers::NONE) => {
                _ = self.toggle_expand_selected();
                return None;
            }

            (KeyCode::Right | KeyCode::Char('l'), KeyModifiers::NONE) => {
                _ = self.expand_selected();
                return None;
            }

            (KeyCode::Left | KeyCode::Char('h'), KeyModifiers::NONE) => {
                _ = self.collapse_or_parent();
                return None;
            }

            _ => {}
        }

        if let Some(selected) = self.selected_item()
            && let Some(action) = selected
                .actions
                .iter()
                .find(|action| action_key_matches(action.key, key))
        {
            if selected.status == InspectorStatus::Pending {
                return None;
            }
            return Some(OverlayOutcome::InspectorAction(action.kind.clone()));
        }

        if let Some(action) = self
            .global_actions
            .iter()
            .find(|action| action_key_matches(action.key, key))
        {
            return Some(OverlayOutcome::InspectorAction(action.kind.clone()));
        }

        if matches!(
            (key.code, key.modifiers),
            (KeyCode::Char('y'), KeyModifiers::NONE)
        ) && self
            .global_actions
            .iter()
            .any(|action| matches!(action.kind, InspectorActionKind::CopySelected))
        {
            return Some(OverlayOutcome::InspectorAction(
                InspectorActionKind::CopySelected,
            ));
        }

        None
    }
}

fn pick_initial_selection(items: &[InspectorItem]) -> Option<InspectorItemId> {
    items
        .iter()
        .find(|item| matches!(item.status, InspectorStatus::Error | InspectorStatus::Warn))
        .or_else(|| items.first())
        .map(|item| item.id.clone())
}

fn action_key_matches(action_key: KeyCode, event: KeyEvent) -> bool {
    if event
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return false;
    }
    match (action_key, event.code) {
        (KeyCode::Char(expected), KeyCode::Char(actual)) if expected == actual => {
            if expected.is_ascii_lowercase() {
                !event.modifiers.contains(KeyModifiers::SHIFT)
            } else {
                true
            }
        }
        (expected, actual) => expected == actual && event.modifiers == KeyModifiers::NONE,
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{
        InspectorAction, InspectorActionKind, InspectorItem, InspectorState, InspectorStatus,
    };
    use crate::input::overlay::OverlayOutcome;
    use crate::test_support::key;

    fn sample_items() -> Vec<InspectorItem> {
        vec![
            InspectorItem {
                id: "plugin:tools".into(),
                depth: 0,
                status: InspectorStatus::Ok,
                name: "tools".into(),
                tag: Some("v1.0.0".into()),
                summary: "2 tools".into(),
                details: vec!["Tools: read, write".into()],
                actions: vec![InspectorAction {
                    kind: InspectorActionKind::ReloadPlugin("tools".into()),
                    key: KeyCode::Char('r'),
                    key_label: "r",
                    label: "restart",
                }],
            },
            InspectorItem {
                id: "plugin:mcp".into(),
                depth: 0,
                status: InspectorStatus::Warn,
                name: "mcp".into(),
                tag: Some("v0.2.0".into()),
                summary: "1 service failed".into(),
                details: vec!["1 service failed".into()],
                actions: vec![InspectorAction {
                    kind: InspectorActionKind::ReloadPlugin("mcp".into()),
                    key: KeyCode::Char('r'),
                    key_label: "r",
                    label: "restart",
                }],
            },
            InspectorItem {
                id: "service:mcp:github".into(),
                depth: 1,
                status: InspectorStatus::Error,
                name: "github".into(),
                tag: None,
                summary: "auth failed".into(),
                details: vec!["HTTP 401 Unauthorized".into(), "Check token".into()],
                actions: vec![InspectorAction {
                    kind: InspectorActionKind::RestartPluginService {
                        plugin: "mcp".into(),
                        service: "github".into(),
                    },
                    key: KeyCode::Char('r'),
                    key_label: "r",
                    label: "restart",
                }],
            },
        ]
    }

    fn global_actions() -> Vec<InspectorAction> {
        vec![
            InspectorAction {
                kind: InspectorActionKind::ReloadAllPlugins,
                key: KeyCode::Char('R'),
                key_label: "R",
                label: "reload all",
            },
            InspectorAction {
                kind: InspectorActionKind::CopySelected,
                key: KeyCode::Char('c'),
                key_label: "c",
                label: "copy",
            },
        ]
    }

    #[test]
    fn initial_selection_focuses_first_error_or_warn_and_navigates_tree() {
        let mut state =
            InspectorState::new("Plugins", "No plugins", sample_items(), global_actions());

        assert_eq!(state.selected_id.as_deref(), Some("plugin:mcp"));

        assert_eq!(state.handle_key(key(KeyCode::Down)), None);
        assert_eq!(state.selected_id.as_deref(), Some("service:mcp:github"));

        assert_eq!(state.handle_key(key(KeyCode::Enter)), None);
        assert!(state.is_expanded("service:mcp:github"));

        assert_eq!(state.handle_key(key(KeyCode::Left)), None);
        assert!(!state.is_expanded("service:mcp:github"));
        assert_eq!(state.selected_id.as_deref(), Some("service:mcp:github"));

        assert_eq!(state.handle_key(key(KeyCode::Left)), None);
        assert_eq!(state.selected_id.as_deref(), Some("plugin:mcp"));

        assert_eq!(state.handle_key(key('k')), None);
        assert_eq!(state.selected_id.as_deref(), Some("plugin:tools"));
    }

    #[test]
    fn item_and_global_actions_respect_pending_status_and_shift_keys() {
        let mut state =
            InspectorState::new("Plugins", "No plugins", sample_items(), global_actions());

        assert_eq!(
            state.handle_key(key('r')),
            Some(OverlayOutcome::InspectorAction(
                InspectorActionKind::ReloadPlugin("mcp".into())
            ))
        );

        let shift_r = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT);
        assert_eq!(
            state.handle_key(shift_r),
            Some(OverlayOutcome::InspectorAction(
                InspectorActionKind::ReloadAllPlugins
            ))
        );

        state.items[1].status = InspectorStatus::Pending;
        assert_eq!(state.handle_key(key('r')), None);
    }

    #[test]
    fn update_items_preserves_selection_and_expansion_by_id() {
        let mut state =
            InspectorState::new("Plugins", "No plugins", sample_items(), global_actions());
        state.select_index(2);
        state.expand_selected();
        assert_eq!(state.selected_id.as_deref(), Some("service:mcp:github"));
        assert!(state.is_expanded("service:mcp:github"));

        let mut reordered = sample_items();
        reordered.reverse();
        state.update_items(reordered, None);
        assert_eq!(state.selected_id.as_deref(), Some("service:mcp:github"));
        assert!(state.is_expanded("service:mcp:github"));

        let pruned = vec![sample_items().remove(0)];
        state.update_items(pruned, None);
        assert_eq!(state.selected_id.as_deref(), Some("plugin:tools"));
    }

    #[test]
    fn format_selected_copy_text_includes_full_details() {
        let mut state =
            InspectorState::new("Plugins", "No plugins", sample_items(), global_actions());
        state.select_index(0);
        assert_eq!(
            state.format_selected_copy_text().as_deref(),
            Some("tools v1.0.0: 2 tools\nTools: read, write")
        );

        state.select_index(2);
        assert_eq!(
            state.format_selected_copy_text().as_deref(),
            Some("github: auth failed\nHTTP 401 Unauthorized\nCheck token")
        );
    }

    #[test]
    fn click_scroll_empty_and_modifier_edge_cases() {
        let mut empty = InspectorState::new("Empty", "Nothing", Vec::new(), global_actions());
        assert_eq!(empty.selected_index(), None);
        assert_eq!(empty.format_selected_copy_text(), None);
        assert!(!empty.select_index(0));
        assert!(!empty.toggle_expand_selected());
        assert!(!empty.expand_selected());
        assert!(!empty.collapse_or_parent());
        empty.move_selection(1);

        empty.update_items(sample_items(), None);
        assert_eq!(empty.selected_id.as_deref(), Some("plugin:mcp"));
        assert!(empty.follow_selection.get());

        empty.click_row(2);
        assert_eq!(empty.selected_id.as_deref(), Some("service:mcp:github"));
        assert!(!empty.is_expanded("service:mcp:github"));
        empty.click_row(2);
        assert!(empty.is_expanded("service:mcp:github"));

        assert_eq!(empty.handle_key(key(KeyCode::PageDown)), None);
        assert_eq!(empty.scroll.offset(), 10);
        assert!(!empty.follow_selection.get());
        assert_eq!(empty.handle_key(key(KeyCode::PageUp)), None);
        assert_eq!(empty.scroll.offset(), 0);

        assert_eq!(empty.handle_key(key(' ')), None);
        assert!(!empty.is_expanded("service:mcp:github"));
        assert_eq!(empty.handle_key(key('l')), None);
        assert!(empty.is_expanded("service:mcp:github"));
        assert_eq!(empty.handle_key(key('h')), None);
        assert!(!empty.is_expanded("service:mcp:github"));

        assert_eq!(
            empty.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
            None
        );

        empty.update_items(Vec::new(), None);
        assert_eq!(empty.selected_id, None);
    }
}
