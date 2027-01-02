//! Unified dock slot state and pane placement invariants for [`super::App`].

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

pub use crate::style::config::DockSlot;
use crate::style::config::{TuiDockSlotConfig, TuiLayoutConfig};
use crate::ui_state::{
    PersistedDockSlot, PersistedDocks, PersistedUiState, UI_STATE_SCHEMA_VERSION,
};

pub(crate) const DOCK_RESIZE_STEP: f32 = 0.04;

/// Content pane that can be hosted inside a [`DockSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneKind {
    Agents,
    SideChat,
    Diff,
    Sessions,
    PluginView,
}

impl PaneKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::SideChat => "side_chat",
            Self::Diff => "diff",
            Self::Sessions => "sessions",
            Self::PluginView => "plugin_view",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Agents => "Agents",
            Self::SideChat => "Chat",
            Self::Diff => "Diff",
            Self::Sessions => "Sessions",
            Self::PluginView => "Plugin",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agents" => Some(Self::Agents),
            "side_chat" | "side-chat" | "chat" | "side" => Some(Self::SideChat),
            "diff" => Some(Self::Diff),
            "sessions" | "session" | "resume" => Some(Self::Sessions),
            "plugin_view" | "plugin-view" | "plugin" => Some(Self::PluginView),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_ephemeral(self) -> bool {
        matches!(self, Self::SideChat | Self::Sessions | Self::PluginView)
    }

    #[must_use]
    pub const fn default_slot(self, cfg: &TuiLayoutConfig) -> DockSlot {
        match self {
            Self::Agents => cfg.panes.agents,
            Self::SideChat => cfg.panes.side_chat,
            Self::Diff => cfg.panes.diff,
            Self::Sessions => cfg.panes.sessions,
            Self::PluginView => cfg.panes.plugin_view,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DockSlotState {
    pub open: bool,
    pub ratio: f32,
    pub tabs: Vec<PaneKind>,
    pub active: Option<PaneKind>,
}

impl DockSlotState {
    #[must_use]
    pub fn new(slot: DockSlot, cfg: TuiDockSlotConfig) -> Self {
        Self {
            open: cfg.open,
            ratio: slot.clamp_ratio(cfg.ratio),
            tabs: Vec::new(),
            active: None,
        }
    }

    /// True when this slot is open and has an active pane to render.
    #[must_use]
    pub const fn is_renderable(&self) -> bool {
        self.open && self.active.is_some()
    }

    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "ratio is clamped to 0.15..=0.55 so rounded percent is in 15..=55"
    )]
    pub fn ratio_percent(&self) -> u8 {
        (self.ratio * 100.0).round() as u8
    }

    fn normalize(&mut self, slot: DockSlot) {
        self.ratio = slot.clamp_ratio(self.ratio);
        if self.tabs.is_empty() {
            self.active = None;
            self.open = false;
        } else if !self.active.is_some_and(|pane| self.tabs.contains(&pane)) {
            self.active = self.tabs.first().copied();
        }
    }

    fn to_persisted(&self) -> PersistedDockSlot {
        PersistedDockSlot {
            open: self.open,
            ratio: Some(self.ratio),
            tabs: self.tabs.iter().map(|p| p.as_str().to_owned()).collect(),
            active: self.active.map(|p| p.as_str().to_owned()),
        }
    }
}

/// Manages left, right, and bottom dock slots while enforcing that each [`PaneKind`] lives in at
/// most one slot at a time.
#[derive(Debug, Clone, PartialEq)]
pub struct DockState {
    pub left: DockSlotState,
    pub right: DockSlotState,
    pub bottom: DockSlotState,
    pub dirty: bool,
    has_persisted_override: bool,
}

impl Default for DockState {
    fn default() -> Self {
        Self::from_layout_config(&TuiLayoutConfig::default())
    }
}

impl DockState {
    #[must_use]
    pub fn from_layout_config(cfg: &TuiLayoutConfig) -> Self {
        let mut state = Self {
            left: DockSlotState::new(DockSlot::Left, cfg.docks.left),
            right: DockSlotState::new(DockSlot::Right, cfg.docks.right),
            bottom: DockSlotState::new(DockSlot::Bottom, cfg.docks.bottom),
            dirty: false,
            has_persisted_override: false,
        };
        for slot in DockSlot::ALL {
            if state.slot(slot).open {
                for pane in [PaneKind::Agents, PaneKind::Diff] {
                    if pane.default_slot(cfg) == slot {
                        state.slot_mut(slot).tabs.push(pane);
                    }
                }
            }
            state.slot_mut(slot).normalize(slot);
        }
        state
    }

    /// Overlays persisted `ui-state.toml` onto declarative `cfg` defaults, clamping ratios,
    /// dropping unknown panes, and deduplicating any [`PaneKind`] across slots.
    #[must_use]
    pub fn from_config_and_persisted(cfg: &TuiLayoutConfig, persisted: &PersistedUiState) -> Self {
        let mut state = Self::from_layout_config(cfg);
        let mut seen = HashSet::new();

        for (slot, persisted_slot) in [
            (DockSlot::Left, persisted.docks.left.as_ref()),
            (DockSlot::Right, persisted.docks.right.as_ref()),
            (DockSlot::Bottom, persisted.docks.bottom.as_ref()),
        ] {
            let target = state.slot_mut(slot);
            if let Some(saved) = persisted_slot {
                target.open = saved.open;
                if let Some(ratio) = saved.ratio {
                    target.ratio = slot.clamp_ratio(ratio);
                }
                target.tabs.clear();
                for raw in &saved.tabs {
                    if let Some(pane) = PaneKind::parse(raw)
                        && !pane.is_ephemeral()
                        && seen.insert(pane)
                    {
                        target.tabs.push(pane);
                    }
                }
                target.active = saved
                    .active
                    .as_deref()
                    .and_then(PaneKind::parse)
                    .filter(|pane| target.tabs.contains(pane));
            } else {
                target.tabs.retain(|pane| seen.insert(*pane));
            }
            target.normalize(slot);
        }

        state.dirty = false;
        state.has_persisted_override = true;
        state
    }

    #[must_use]
    pub fn to_persisted(&self) -> PersistedUiState {
        PersistedUiState {
            schema_version: UI_STATE_SCHEMA_VERSION,
            docks: PersistedDocks {
                left: Some(self.left.to_persisted()),
                right: Some(self.right.to_persisted()),
                bottom: Some(self.bottom.to_persisted()),
            },
        }
    }

    #[must_use]
    pub const fn has_persisted_override(&self) -> bool {
        self.has_persisted_override
    }

    #[must_use]
    pub fn has_any_tabs(&self) -> bool {
        DockSlot::ALL
            .into_iter()
            .any(|slot| !self.slot(slot).tabs.is_empty())
    }

    #[must_use]
    pub const fn slot(&self, slot: DockSlot) -> &DockSlotState {
        match slot {
            DockSlot::Left => &self.left,
            DockSlot::Right => &self.right,
            DockSlot::Bottom => &self.bottom,
        }
    }

    #[must_use]
    pub const fn slot_mut(&mut self, slot: DockSlot) -> &mut DockSlotState {
        match slot {
            DockSlot::Left => &mut self.left,
            DockSlot::Right => &mut self.right,
            DockSlot::Bottom => &mut self.bottom,
        }
    }

    #[must_use]
    pub fn slot_of(&self, pane: PaneKind) -> Option<DockSlot> {
        DockSlot::ALL
            .into_iter()
            .find(|&slot| self.slot(slot).tabs.contains(&pane))
    }

    /// True when `pane` is the active tab of an open dock slot.
    #[must_use]
    pub fn is_pane_active(&self, pane: PaneKind) -> bool {
        self.slot_of(pane).is_some_and(|slot| {
            let s = self.slot(slot);
            s.open && s.active == Some(pane)
        })
    }

    /// Opens `pane` in its current slot if already docked, or in `default_slot` otherwise.
    pub fn open_pane(&mut self, pane: PaneKind, default_slot: DockSlot) -> DockSlot {
        let target = self.slot_of(pane).unwrap_or(default_slot);
        self.move_pane(pane, target);
        target
    }

    /// Moves `pane` into `target` (removing it from any other slot), activates it, and opens
    /// `target`.
    pub fn move_pane(&mut self, pane: PaneKind, target: DockSlot) {
        for slot in DockSlot::ALL {
            if slot != target {
                let s = self.slot_mut(slot);
                let before = s.tabs.len();
                s.tabs.retain(|&p| p != pane);
                if s.tabs.len() != before {
                    s.normalize(slot);
                }
            }
        }
        let dst = self.slot_mut(target);
        if !dst.tabs.contains(&pane) {
            dst.tabs.push(pane);
        }
        dst.active = Some(pane);
        dst.open = true;
        dst.normalize(target);
        self.dirty = true;
    }

    /// Removes `pane` from whichever slot holds it, closing that slot if it becomes empty.
    pub fn close_pane(&mut self, pane: PaneKind) -> Option<DockSlot> {
        let slot = self.slot_of(pane)?;
        let s = self.slot_mut(slot);
        s.tabs.retain(|&p| p != pane);
        if s.active == Some(pane) {
            s.active = s.tabs.first().copied();
        }
        s.normalize(slot);
        self.dirty = true;
        Some(slot)
    }

    /// Hides `pane` without removing its tab if it is the active tab of an open slot.
    pub fn hide_pane_slot(&mut self, pane: PaneKind) -> Option<DockSlot> {
        let slot = self.slot_of(pane)?;
        let s = self.slot_mut(slot);
        if s.open && s.active == Some(pane) {
            s.open = false;
            self.dirty = true;
            return Some(slot);
        }
        None
    }

    pub fn activate_tab(&mut self, slot: DockSlot, pane: PaneKind) -> bool {
        let s = self.slot_mut(slot);
        if !s.tabs.contains(&pane) {
            return false;
        }
        let changed = !s.open || s.active != Some(pane);
        s.active = Some(pane);
        s.open = true;
        if changed {
            self.dirty = true;
        }
        true
    }

    pub fn close_slot(&mut self, slot: DockSlot) -> bool {
        let s = self.slot_mut(slot);
        if !s.open {
            return false;
        }
        s.open = false;
        self.dirty = true;
        true
    }

    /// Toggles `slot` open or closed, populating `fallback_pane` if opening an empty slot.
    pub fn toggle_slot(&mut self, slot: DockSlot, fallback_pane: Option<PaneKind>) -> bool {
        let s = self.slot_mut(slot);
        if s.open {
            s.open = false;
            self.dirty = true;
            return false;
        }
        if s.tabs.is_empty() {
            if let Some(pane) = fallback_pane {
                self.move_pane(pane, slot);
                return true;
            }
            return false;
        }
        s.open = true;
        s.normalize(slot);
        self.dirty = true;
        true
    }

    pub fn set_ratio(&mut self, slot: DockSlot, ratio: f32) -> bool {
        let clamped = slot.clamp_ratio(ratio);
        let s = self.slot_mut(slot);
        if (s.ratio - clamped).abs() <= 1e-4 {
            return false;
        }
        s.ratio = clamped;
        self.dirty = true;
        true
    }

    pub fn adjust_ratio(&mut self, slot: DockSlot, delta: f32) -> bool {
        let next = self.slot(slot).ratio + delta;
        self.set_ratio(slot, next)
    }

    pub fn reset_ratio(&mut self, slot: DockSlot, cfg: &TuiLayoutConfig) -> bool {
        let default = cfg.docks.slot(slot).ratio;
        self.set_ratio(slot, default)
    }

    pub fn reset_to_config(&mut self, cfg: &TuiLayoutConfig) {
        let mut fresh = Self::from_layout_config(cfg);
        fresh.dirty = true;
        *self = fresh;
    }

    /// Picks the default resize target when no dock slot is focused.
    #[must_use]
    pub fn preferred_resize_slot(&self) -> Option<DockSlot> {
        [DockSlot::Right, DockSlot::Left, DockSlot::Bottom]
            .into_iter()
            .find(|&slot| self.slot(slot).is_renderable())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::{DockSlot, DockState, PaneKind};
    use crate::app::{
        AppAction, FocusTarget, NO_PLUGIN_VIEW_NOTICE, NormalFocus, SessionTarget,
        SessionViewState, TranscriptEntry,
    };
    use crate::notices::NoticeSeverity;
    use crate::render::hit_map::HitTarget;
    use crate::render::plugin_view_types::{CachedPluginView, CachedViewTab};
    use crate::render::ui::{plugin_view_dock_body_size, render};
    use crate::style::config::{
        BOTTOM_DOCK_MAX_RATIO, SIDE_DOCK_MAX_RATIO, SIDE_DOCK_MIN_RATIO, TuiLayoutConfig,
    };
    use crate::test_support::{key, test_app, type_text};
    use crate::ui_state::{
        PersistedDockSlot, PersistedDocks, PersistedUiState, UI_STATE_SCHEMA_VERSION, UiStateStore,
    };

    #[test]
    fn from_config_and_persisted_clamps_deduplicates_and_drops_unknown_panes() {
        let cfg = TuiLayoutConfig::default();
        let persisted = PersistedUiState {
            schema_version: UI_STATE_SCHEMA_VERSION,
            docks: PersistedDocks {
                left: Some(PersistedDockSlot {
                    open: true,
                    ratio: Some(0.95),
                    tabs: vec!["agents".into(), "unknown_future".into(), "diff".into()],
                    active: Some("unknown_future".into()),
                }),
                right: Some(PersistedDockSlot {
                    open: true,
                    ratio: Some(0.02),
                    tabs: vec![
                        "diff".into(),
                        "side_chat".into(),
                        "sessions".into(),
                        "plugin_view".into(),
                    ],
                    active: Some("diff".into()),
                }),
                bottom: Some(PersistedDockSlot {
                    open: true,
                    ratio: Some(0.99),
                    tabs: vec!["nonexistent".into()],
                    active: None,
                }),
            },
        };

        let state = DockState::from_config_and_persisted(&cfg, &persisted);

        assert!(state.left.open);
        assert!((state.left.ratio - SIDE_DOCK_MAX_RATIO).abs() < 1e-5);
        assert_eq!(state.left.tabs, vec![PaneKind::Agents, PaneKind::Diff]);
        assert_eq!(state.left.active, Some(PaneKind::Agents));

        assert!(!state.right.open);
        assert!((state.right.ratio - SIDE_DOCK_MIN_RATIO).abs() < 1e-5);
        assert_eq!(state.right.tabs, []);
        assert_eq!(state.right.active, None);

        assert!(!state.bottom.open);
        assert!((state.bottom.ratio - BOTTOM_DOCK_MAX_RATIO).abs() < 1e-5);
        assert_eq!(state.bottom.tabs, []);
        assert_eq!(state.bottom.active, None);
        assert!(state.has_persisted_override());
        assert!(!state.dirty);
    }

    #[test]
    fn move_pane_enforces_single_slot_invariant_and_closes_emptied_slot() {
        let mut state = DockState::default();
        state.open_pane(PaneKind::Agents, DockSlot::Left);
        assert_eq!(state.slot_of(PaneKind::Agents), Some(DockSlot::Left));
        assert!(state.left.open);

        state.move_pane(PaneKind::Agents, DockSlot::Right);
        assert_eq!(state.slot_of(PaneKind::Agents), Some(DockSlot::Right));
        assert!(!state.left.open);
        assert_eq!(state.left.tabs, []);
        assert!(state.right.open);
        assert_eq!(state.right.active, Some(PaneKind::Agents));
    }

    #[test]
    fn corrupt_ui_state_emits_warn_toast_without_overwriting_until_mutation() {
        let store = UiStateStore::in_memory_with_raw("schema_version = 99\n");
        let mut app = test_app().with_ui_state_store(store);

        assert!(
            app.notices()
                .iter()
                .any(|n| n.severity == NoticeSeverity::Warn && n.message.contains("ui-state.toml")),
            "corrupt/unsupported ui-state.toml must emit a Warn toast"
        );
        assert_eq!(
            app.env
                .ui_state_store
                .as_ref()
                .and_then(UiStateStore::raw_in_memory),
            Some("schema_version = 99\n"),
            "fallback must not overwrite persisted file before user mutation"
        );

        type_text(&mut app, "/layout reset");
        _ = app.handle_key(key(KeyCode::Enter));
        let persisted = app
            .env
            .ui_state_store
            .as_ref()
            .and_then(UiStateStore::raw_in_memory)
            .expect("reset must flush ui-state");
        assert!(persisted.contains("schema_version = 1"));
    }

    #[test]
    fn divider_drag_updates_ratio_without_selection_and_double_click_resets() {
        let mut app = test_app().with_ui_state_store(UiStateStore::in_memory());
        app.dock.move_pane(PaneKind::Agents, DockSlot::Left);
        let initial_ratio = app.dock().left.ratio;

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).expect("terminal");
        terminal.draw(|frame| render(&app, frame)).expect("render");
        let div = app
            .last_dock_layout
            .get()
            .expect("layout")
            .left_divider
            .expect("left divider");

        let t0 = Instant::now();
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: div.x,
            row: div.y + 5,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(app.handle_mouse_at(down, t0), None);
        assert!(app.is_dragging_divider(DockSlot::Left));
        assert!(!app.is_selecting_text());

        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: div.x + 12,
            row: div.y + 5,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            app.handle_mouse_at(drag, t0 + Duration::from_millis(20)),
            None
        );
        assert!(app.dock().left.ratio > initial_ratio);
        assert!(app.dock().dirty, "drag must not flush until mouse-up");
        assert!(!app.is_selecting_text());

        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: div.x + 12,
            row: div.y + 5,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            app.handle_mouse_at(up, t0 + Duration::from_millis(40)),
            None
        );
        assert!(!app.is_dragging_divider(DockSlot::Left));
        assert!(!app.dock().dirty, "mouse-up must flush ui-state");

        terminal
            .draw(|frame| render(&app, frame))
            .expect("re-render after drag");
        let new_div = app
            .last_dock_layout
            .get()
            .expect("layout")
            .left_divider
            .expect("left divider");

        let click1_down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: new_div.x,
            row: new_div.y + 5,
            modifiers: KeyModifiers::NONE,
        };
        let click1_up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: new_div.x,
            row: new_div.y + 5,
            modifiers: KeyModifiers::NONE,
        };
        let t1 = t0 + Duration::from_secs(1);
        _ = app.handle_mouse_at(click1_down, t1);
        _ = app.handle_mouse_at(click1_up, t1 + Duration::from_millis(10));
        _ = app.handle_mouse_at(click1_down, t1 + Duration::from_millis(100));
        _ = app.handle_mouse_at(click1_up, t1 + Duration::from_millis(110));

        assert!(
            (app.dock().left.ratio - app.tui_config().layout.docks.left.ratio).abs() < 1e-4,
            "double-click on divider must reset ratio to config default"
        );
    }

    #[test]
    fn layout_slash_commands_dock_toggle_size_show_and_reset() {
        let mut app = test_app().with_ui_state_store(UiStateStore::in_memory());

        type_text(&mut app, "/layout dock agents bottom");
        _ = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.dock().slot_of(PaneKind::Agents), Some(DockSlot::Bottom));
        assert!(app.dock().bottom.open);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(DockSlot::Bottom))
        );

        app.focus_composer();
        type_text(&mut app, "/layout size bottom 40");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!((app.dock().bottom.ratio - 0.40).abs() < 1e-4);

        type_text(&mut app, "/layout toggle bottom");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.dock().bottom.open);

        type_text(&mut app, "/layout");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(app.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::System(msg) if msg.starts_with("Layout:") && msg.contains("bottom: closed (40%")
        )));

        type_text(&mut app, "/layout reset");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.dock().bottom.open);
        assert!(
            (app.dock().bottom.ratio - app.tui_config().layout.docks.bottom.ratio).abs() < 1e-4
        );
    }

    #[test]
    fn right_and_bottom_divider_drag_clamp_and_keyboard_resize() {
        let mut app = test_app().with_ui_state_store(UiStateStore::in_memory());
        _ = app.open_diff_pane(true);
        app.dock.move_pane(PaneKind::Agents, DockSlot::Bottom);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).expect("term");
        terminal.draw(|frame| render(&app, frame)).expect("render");
        let layout = app.last_dock_layout.get().expect("layout");
        let right_div = layout.right_divider.expect("right divider");
        let bottom_div = layout.bottom_divider.expect("bottom divider");

        let t0 = Instant::now();
        for (slot, start, end) in [
            (
                DockSlot::Right,
                (right_div.x, right_div.y + 3),
                (right_div.x - 40, right_div.y + 3),
            ),
            (
                DockSlot::Bottom,
                (bottom_div.x + 2, bottom_div.y),
                (bottom_div.x + 2, bottom_div.y - 20),
            ),
        ] {
            let before = app.dock().slot(slot).ratio;
            let down = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: start.0,
                row: start.1,
                modifiers: KeyModifiers::NONE,
            };
            let drag = MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: end.0,
                row: end.1,
                modifiers: KeyModifiers::NONE,
            };
            let up = MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: end.0,
                row: end.1,
                modifiers: KeyModifiers::NONE,
            };
            assert_eq!(app.handle_mouse_at(down, t0), None);
            assert_eq!(
                app.handle_mouse_at(drag, t0 + Duration::from_millis(10)),
                None
            );
            assert_eq!(
                app.handle_mouse_at(up, t0 + Duration::from_millis(20)),
                None
            );
            assert!(app.dock().slot(slot).ratio > before);
            assert!(app.dock().slot(slot).ratio <= slot.max_ratio() + 1e-4);
        }

        let before = app.dock().right.ratio;
        assert!(app.resize_active_dock(-0.04));
        assert!(app.dock().right.ratio < before);
    }

    #[test]
    fn dock_tab_and_close_clicks_switch_emit_actions_and_close_slot() {
        let mut app = test_app().with_ui_state_store(UiStateStore::in_memory());
        app.dock.move_pane(PaneKind::Agents, DockSlot::Right);
        app.dock.move_pane(PaneKind::Diff, DockSlot::Right);
        app.dock.activate_tab(DockSlot::Right, PaneKind::Agents);

        let mut terminal = Terminal::new(TestBackend::new(120, 24)).expect("term");
        terminal.draw(|frame| render(&app, frame)).expect("render");
        let find_target = |app: &crate::app::App, target: HitTarget| {
            let hits = app.hit_map().borrow();
            (0..24)
                .find_map(|y| {
                    (0..120).find_map(|x| {
                        (hits.hit_test(x, y) == Some(target.clone())).then_some((x, y))
                    })
                })
                .expect("target hit")
        };
        let click = |app: &mut crate::app::App, x: u16, y: u16| {
            let down = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            };
            let up = MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            };
            _ = app.handle_mouse(down);
            app.handle_mouse(up)
        };

        let (tab_x, tab_y) = find_target(
            &app,
            HitTarget::DockTab {
                slot: DockSlot::Right,
                pane: PaneKind::Diff,
            },
        );
        assert!(matches!(
            click(&mut app, tab_x, tab_y),
            Some(AppAction::RefreshDiff { manual: false, .. })
        ));
        assert_eq!(app.dock().right.active, Some(PaneKind::Diff));

        terminal
            .draw(|frame| render(&app, frame))
            .expect("re-render");
        let (close_x, close_y) = find_target(&app, HitTarget::DockClose(DockSlot::Right));
        assert_eq!(click(&mut app, close_x, close_y), None);
        assert!(!app.dock().right.open);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary)
        );
    }

    #[test]
    fn layout_command_validates_args_emits_actions_and_guards_subagents() {
        let mut app = test_app();
        for bad in [
            "/layout unknown",
            "/layout dock bogus left",
            "/layout dock diff middle",
            "/layout toggle bogus",
            "/layout size left 0",
            "/layout size left 100",
            "/layout size left abc",
        ] {
            let before = app.entries().len();
            type_text(&mut app, bad);
            assert_eq!(app.handle_key(key(KeyCode::Enter)), None, "{bad}");
            assert!(app.entries().len() > before, "{bad} must emit error");
        }

        type_text(&mut app, "/layout dock chat left");
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::OpenSideChat { .. })
        ));
        app.focus_composer();

        _ = app.insert_session(
            SessionTarget::Subagent("w1".into()),
            SessionViewState::new("test-model"),
        );
        assert!(app.focus_session(SessionTarget::Subagent("w1".into())));
        type_text(&mut app, "/layout dock diff right");
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
        assert!(!app.is_diff_pane_open());
    }

    #[test]
    fn sessions_and_plugin_view_dock_layout_commands_and_narrow_fallback() {
        let mut app = test_app().with_ui_state_store(UiStateStore::in_memory());
        let sample_plugin = || CachedPluginView {
            title: "Stats".into(),
            subtitle: None,
            filters: Vec::new(),
            active_filter: None,
            footer: None,
            tabs: vec![CachedViewTab {
                id: "overview".into(),
                label: "Overview".into(),
                scope_label: None,
                filterable: false,
                lines: vec![ratatui::text::Line::raw("Tokens: 12k")],
                regions: Vec::new(),
            }],
            single_tab_shorthand: false,
        };

        app.open_resume_picker(Vec::new());
        assert!(app.is_resume_picker_open());
        assert_eq!(
            app.dock().slot_of(PaneKind::Sessions),
            Some(DockSlot::Right)
        );
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(DockSlot::Right))
        );

        let mut wide_term = Terminal::new(TestBackend::new(120, 30)).expect("wide term");
        wide_term.draw(|frame| render(&app, frame)).expect("wide");
        let wide_layout = app.last_dock_layout.get().expect("wide layout");
        assert!(wide_layout.is_wide);
        assert!(wide_layout.right.is_some());
        assert!(wide_layout.narrow_fullscreen.is_none());

        let mut short_narrow = Terminal::new(TestBackend::new(80, 12)).expect("narrow term");
        short_narrow
            .draw(|frame| render(&app, frame))
            .expect("narrow");
        let narrow_layout = app.last_dock_layout.get().expect("narrow layout");
        assert!(!narrow_layout.is_wide);
        assert_eq!(narrow_layout.narrow_fullscreen, Some(DockSlot::Right));

        app.focus_composer();
        type_text(&mut app, "/layout dock sessions left");
        _ = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.dock().slot_of(PaneKind::Sessions), Some(DockSlot::Left));

        app.focus_composer();
        type_text(&mut app, "/layout toggle sessions");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.is_resume_picker_open());

        app.open_plugin_view(
            "stats".into(),
            "stats".into(),
            sample_plugin(),
            "30d".into(),
            (120, 30),
        );
        assert!(app.is_plugin_view_open());
        assert_eq!(
            app.dock().slot_of(PaneKind::PluginView),
            Some(DockSlot::Bottom)
        );

        app.focus_composer();
        type_text(&mut app, "/layout dock plugin right");
        _ = app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.dock().slot_of(PaneKind::PluginView),
            Some(DockSlot::Right)
        );

        short_narrow
            .draw(|frame| render(&app, frame))
            .expect("narrow plugin");
        assert_eq!(
            app.last_dock_layout
                .get()
                .expect("narrow plugin layout")
                .narrow_fullscreen,
            Some(DockSlot::Right)
        );

        app.focus_composer();
        type_text(&mut app, "/layout toggle plugin");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.is_plugin_view_open());
    }

    #[test]
    fn closed_state_layout_commands_and_subagent_guard_for_sessions_and_plugin() {
        let mut app = test_app();

        // Without a session store or plugin view, `/layout dock` rolls back cleanly.
        type_text(&mut app, "/layout dock sessions left");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.is_resume_picker_open());
        assert_eq!(app.dock().slot_of(PaneKind::Sessions), None);
        assert_eq!(
            app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary)
        );

        type_text(&mut app, "/layout dock plugin right");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.is_plugin_view_open());
        assert_eq!(app.dock().slot_of(PaneKind::PluginView), None);
        assert!(
            app.notices()
                .iter()
                .any(|n| n.message == NO_PLUGIN_VIEW_NOTICE)
        );

        type_text(&mut app, "/layout toggle plugin");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.is_plugin_view_open());

        // Subagent guard blocks `/layout dock|toggle sessions`.
        _ = app.insert_session(
            SessionTarget::Subagent("w1".into()),
            SessionViewState::new("test-model"),
        );
        assert!(app.focus_session(SessionTarget::Subagent("w1".into())));
        type_text(&mut app, "/layout dock sessions right");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.is_resume_picker_open());
        type_text(&mut app, "/layout toggle sessions");
        _ = app.handle_key(key(KeyCode::Enter));
        assert!(!app.is_resume_picker_open());
    }

    #[test]
    fn plugin_view_bottom_min_height_body_size_help_key_and_notice_isolation() {
        let mut app = test_app().with_ui_state_store(UiStateStore::in_memory());
        let view = CachedPluginView {
            title: "Stats".into(),
            subtitle: None,
            filters: Vec::new(),
            active_filter: None,
            footer: None,
            tabs: vec![CachedViewTab {
                id: "overview".into(),
                label: "Overview".into(),
                scope_label: None,
                filterable: false,
                lines: vec![ratatui::text::Line::raw("Tokens: 12k")],
                regions: Vec::new(),
            }],
            single_tab_shorthand: false,
        };

        // On a wide 120x25 terminal, Bottom PluginView promotes to narrow_fullscreen (< 27 rows),
        // while at 120x30 it docks at the bottom and moving to Right changes body size.
        app.open_plugin_view(
            "stats".into(),
            "stats".into(),
            view,
            "30d".into(),
            (120, 25),
        );
        let mut short_wide = Terminal::new(TestBackend::new(120, 25)).expect("short wide");
        short_wide
            .draw(|frame| render(&app, frame))
            .expect("render short wide");
        assert_eq!(
            app.last_dock_layout
                .get()
                .expect("layout")
                .narrow_fullscreen,
            Some(DockSlot::Bottom)
        );
        let full_body = plugin_view_dock_body_size(&app, (120, 25));

        let mut tall_wide = Terminal::new(TestBackend::new(120, 30)).expect("tall wide");
        tall_wide
            .draw(|frame| render(&app, frame))
            .expect("render tall wide");
        let tall_layout = app.last_dock_layout.get().expect("tall layout");
        assert!(tall_layout.narrow_fullscreen.is_none());
        assert!(tall_layout.bottom.is_some());

        // Moving PluginView to Right changes computed body size and marks resize needed.
        app.dock.move_pane(PaneKind::PluginView, DockSlot::Right);
        let right_body = plugin_view_dock_body_size(&app, (120, 25));
        assert!(right_body.0 < full_body.0);
        assert!(app.needs_plugin_view_resize((120, 25)));

        // `?` opens the help overlay from PluginView.
        _ = app.handle_key(key(KeyCode::Char('?')));
        assert!(app.overlay().is_some());
        _ = app.handle_key(key(KeyCode::Esc));
        assert!(app.overlay().is_none());

        // Simultaneous Sessions (left) + PluginView (right): notices stay isolated per surface.
        app.dock.move_pane(PaneKind::PluginView, DockSlot::Right);
        app.open_resume_picker(Vec::new());
        app.dock.move_pane(PaneKind::Sessions, DockSlot::Left);
        app.set_normal_focus(NormalFocus::Dock(DockSlot::Left));

        // `?` on empty Sessions search opens help overlay.
        _ = app.handle_key(key(KeyCode::Char('?')));
        assert!(app.overlay().is_some());
        _ = app.handle_key(key(KeyCode::Esc));

        // Notice set while Sessions is focused does not leak to PluginView or clear on PluginView close.
        app.set_fullscreen_notice(
            NoticeSeverity::Info,
            "sessions-only notice",
            Duration::from_secs(5),
        );
        assert!(
            app.fullscreen_notice_for(crate::app::NoticeSurface::Sessions)
                .is_some()
        );
        assert!(
            app.fullscreen_notice_for(crate::app::NoticeSurface::PluginView)
                .is_none()
        );
        app.close_plugin_view();
        assert_eq!(
            app.fullscreen_notice_for(crate::app::NoticeSurface::Sessions)
                .map(|n| n.message.as_str()),
            Some("sessions-only notice")
        );
    }
}
