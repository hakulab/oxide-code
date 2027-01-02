//! Dockable interactive plugin view state and keyboard dispatch.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::dispatch::is_help_shortcut;
use super::dock::PaneKind;
use super::types::NoticeSurface;
use super::{App, AppAction, NO_PLUGIN_VIEW_NOTICE, PluginViewState, TopScrollState};
use crate::input::dismiss::DismissPolicy;
use crate::notices::NoticeSeverity;
use crate::render::plugin_view_types::{CachedPluginView, CachedViewTab};
use crate::render::ui::plugin_view_dock_body_size;

impl PluginViewState {
    pub(crate) fn new(
        plugin_name: String,
        command_name: String,
        view: CachedPluginView,
        last_args: String,
        rendered_viewport: (u16, u16),
        rendered_body_size: (u16, u16),
        generation: u64,
    ) -> Self {
        Self {
            plugin_name,
            command_name,
            view,
            last_args,
            rendered_viewport,
            requested_viewport: None,
            rendered_body_size,
            requested_body_size: None,
            generation,
            active_tab: 0,
            scroll: TopScrollState::new(),
        }
    }

    #[must_use]
    pub fn active_tab(&self) -> Option<&CachedViewTab> {
        self.view.tabs.get(self.active_tab)
    }

    #[must_use]
    pub(crate) fn active_filter_index(&self) -> Option<usize> {
        let active_id = self.view.active_filter.as_deref()?;
        self.view
            .filters
            .iter()
            .position(|filter| filter.id == active_id)
    }

    #[must_use]
    pub(crate) fn can_cycle_filters(&self) -> bool {
        self.active_tab().is_some_and(|tab| tab.filterable) && self.view.filters.len() > 1
    }

    pub(crate) fn next_tab(&mut self) {
        let count = self.view.tabs.len();
        if count <= 1 {
            return;
        }
        self.active_tab = (self.active_tab + 1) % count;
        self.scroll.reset();
    }

    pub(crate) fn prev_tab(&mut self) {
        let count = self.view.tabs.len();
        if count <= 1 {
            return;
        }
        self.active_tab = (self.active_tab + count - 1) % count;
        self.scroll.reset();
    }

    pub(crate) fn select_tab(&mut self, idx: usize) -> bool {
        if idx >= self.view.tabs.len() {
            return false;
        }
        if self.active_tab != idx {
            self.active_tab = idx;
            self.scroll.reset();
        }
        true
    }

    pub(crate) fn cycle_filter_action(&self, forward: bool) -> Option<AppAction> {
        if !self.can_cycle_filters() {
            return None;
        }
        let count = self.view.filters.len();
        let next_idx = match self.active_filter_index() {
            Some(idx) if forward => (idx + 1) % count,
            Some(idx) => (idx + count - 1) % count,
            None => 0,
        };
        let filter = self.view.filters.get(next_idx)?;
        Some(self.invoke_action(filter.args.clone()))
    }

    pub(crate) fn select_filter_action(&self, idx: usize) -> Option<AppAction> {
        if !self.active_tab().is_some_and(|tab| tab.filterable) {
            return None;
        }
        let filter = self.view.filters.get(idx)?;
        Some(self.invoke_action(filter.args.clone()))
    }

    #[must_use]
    pub fn copy_text(&self) -> Option<String> {
        self.view.format_tab_text(self.active_tab)
    }

    pub(crate) fn copy_action(&self) -> Option<AppAction> {
        self.copy_text().map(AppAction::CopyToClipboard)
    }

    pub(crate) fn refresh_action(&self) -> AppAction {
        let args = self
            .active_filter_index()
            .and_then(|idx| self.view.filters.get(idx))
            .map_or_else(|| self.last_args.clone(), |filter| filter.args.clone());
        self.invoke_action(args)
    }

    #[must_use]
    fn needs_resize_refresh(&self, viewport: (u16, u16), body_size: (u16, u16)) -> bool {
        self.requested_viewport.unwrap_or(self.rendered_viewport) != viewport
            || self.requested_body_size.unwrap_or(self.rendered_body_size) != body_size
    }

    pub(crate) fn invoke_action(&self, args: String) -> AppAction {
        AppAction::InvokePluginCommand {
            plugin: self.plugin_name.clone(),
            command: self.command_name.clone(),
            args,
        }
    }
}

impl App {
    #[must_use]
    pub fn is_plugin_view_open(&self) -> bool {
        self.plugin_view.is_some() && self.dock.is_pane_active(PaneKind::PluginView)
    }

    #[must_use]
    pub fn is_plugin_view_focused(&self) -> bool {
        self.plugin_view.is_some() && self.is_dock_pane_focused(PaneKind::PluginView)
    }

    #[must_use]
    pub(crate) fn needs_plugin_view_resize(&self, viewport: (u16, u16)) -> bool {
        if !self.is_plugin_view_open() {
            return false;
        }
        let body_size = plugin_view_dock_body_size(self, viewport);
        self.plugin_view
            .as_ref()
            .is_some_and(|state| state.needs_resize_refresh(viewport, body_size))
    }

    /// Updates in place (clamping `active_tab` and resetting scroll) when
    /// `(plugin_name, command_name)` already matches, and ignores views with no tabs or while a
    /// blocking permission prompt is active or queued.
    pub fn open_plugin_view(
        &mut self,
        plugin_name: String,
        command_name: String,
        view: CachedPluginView,
        args: String,
        viewport: (u16, u16),
    ) {
        if view.tabs.is_empty()
            || self
                .pending_permission_for(self.sessions.focused())
                .is_some()
        {
            return;
        }
        let generation = self.next_plugin_view_generation();
        let body_size = plugin_view_dock_body_size(self, viewport);
        if let Some(state) = self.plugin_view.as_mut()
            && state.plugin_name == plugin_name
            && state.command_name == command_name
        {
            state.active_tab = state.active_tab.min(view.tabs.len() - 1);
            state.view = view;
            state.last_args = args;
            state.rendered_viewport = viewport;
            state.requested_viewport = None;
            state.rendered_body_size = body_size;
            state.requested_body_size = None;
            state.generation = generation;
            state.scroll.reset();
        } else {
            self.clear_overlay();
            self.last_click = None;
            self.active_session_mut().composer.clear_trigger();
            self.plugin_view = Some(PluginViewState::new(
                plugin_name,
                command_name,
                view,
                args,
                viewport,
                body_size,
                generation,
            ));
            self.clear_fullscreen_notice_for(NoticeSurface::PluginView);
        }
        _ = self.open_and_focus_dock_pane(PaneKind::PluginView);
    }

    pub fn close_plugin_view(&mut self) {
        let had_view = self.plugin_view.take().is_some();
        self.clear_fullscreen_notice_for(NoticeSurface::PluginView);
        self.last_click = None;
        self.close_dock_pane_and_refocus(PaneKind::PluginView);
        if had_view && self.overlay.is_none() && self.permissions.active.is_none() {
            self.promote_next_permission();
        }
    }

    pub fn toggle_plugin_view_pane(&mut self) {
        if self.is_plugin_view_open() {
            self.close_plugin_view();
            return;
        }
        if self.plugin_view.is_some() {
            _ = self.open_and_focus_dock_pane(PaneKind::PluginView);
            return;
        }
        self.push_notice("layout", NoticeSeverity::Info, NO_PLUGIN_VIEW_NOTICE);
    }

    fn next_plugin_view_generation(&mut self) -> u64 {
        self.plugin_view_generation = self.plugin_view_generation.wrapping_add(1);
        self.plugin_view_generation
    }

    /// Advances `state.generation` at spawn time so overlapping resizes drop stale responses.
    pub(crate) fn begin_plugin_view_resize(
        &mut self,
        viewport: (u16, u16),
    ) -> Option<(String, String, String, u64)> {
        let body_size = plugin_view_dock_body_size(self, viewport);
        let needs_refresh = self
            .plugin_view
            .as_ref()
            .is_some_and(|state| state.needs_resize_refresh(viewport, body_size));
        if !needs_refresh {
            return None;
        }
        let generation = self.next_plugin_view_generation();
        let state = self.plugin_view.as_mut()?;
        state.generation = generation;
        state.requested_viewport = Some(viewport);
        state.requested_body_size = Some(body_size);
        Some((
            state.plugin_name.clone(),
            state.command_name.clone(),
            state.last_args.clone(),
            generation,
        ))
    }

    /// Clears a matching in-flight resize request when the refresh fails or returns no view.
    pub(crate) fn clear_plugin_view_resize_request(
        &mut self,
        plugin_name: &str,
        command_name: &str,
        expected_generation: u64,
    ) {
        if let Some(state) = self.plugin_view.as_mut()
            && state.plugin_name == plugin_name
            && state.command_name == command_name
            && state.generation == expected_generation
        {
            state.requested_viewport = None;
            state.requested_body_size = None;
        }
    }

    /// Drops stale generations or mismatched views, returning `false`. Preserves `active_tab` and
    /// clamps `scroll`.
    pub fn apply_plugin_view_resize(
        &mut self,
        plugin_name: &str,
        command_name: &str,
        view: CachedPluginView,
        args: String,
        viewport: (u16, u16),
        expected_generation: u64,
    ) -> bool {
        if view.tabs.is_empty() {
            self.clear_plugin_view_resize_request(plugin_name, command_name, expected_generation);
            return false;
        }
        let fallback_body_size = plugin_view_dock_body_size(self, viewport);
        let Some(state) = self.plugin_view.as_mut() else {
            return false;
        };
        if state.plugin_name != plugin_name
            || state.command_name != command_name
            || state.generation != expected_generation
        {
            return false;
        }
        let rendered_body_size = state
            .requested_body_size
            .take()
            .unwrap_or(fallback_body_size);
        state.active_tab = state.active_tab.min(view.tabs.len() - 1);
        let new_line_count = view.tabs[state.active_tab].lines.len();
        let vh = usize::from(state.scroll.viewport_height());
        let max_scroll = if vh > 0 {
            u16::try_from(new_line_count.saturating_sub(vh)).unwrap_or(u16::MAX)
        } else {
            u16::try_from(new_line_count.saturating_sub(1)).unwrap_or(u16::MAX)
        };
        _ = state.scroll.clamp(max_scroll);
        state.view = view;
        state.last_args = args;
        state.rendered_viewport = viewport;
        state.requested_viewport = None;
        state.rendered_body_size = rendered_body_size;
        true
    }

    pub(super) fn handle_plugin_view_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if DismissPolicy::EscOrQ.matches(key) {
            self.close_plugin_view();
            return None;
        }
        match (key.code, key.modifiers) {
            _ if is_help_shortcut(key) => {
                self.open_help_overlay(None);
                None
            }
            (KeyCode::Tab | KeyCode::Right | KeyCode::Char('l'), KeyModifiers::NONE) => {
                if let Some(state) = self.plugin_view.as_mut() {
                    state.next_tab();
                }
                None
            }

            (KeyCode::BackTab, _) | (KeyCode::Left | KeyCode::Char('h'), KeyModifiers::NONE) => {
                if let Some(state) = self.plugin_view.as_mut() {
                    state.prev_tab();
                }
                None
            }

            (KeyCode::Char(ch @ '1'..='9'), KeyModifiers::NONE) => {
                if let Some(state) = self.plugin_view.as_mut() {
                    state.select_tab(usize::from((ch as u8) - b'1'));
                }
                None
            }

            (KeyCode::Char('t' | 'f' | ']'), KeyModifiers::NONE) => {
                let state = self.plugin_view.as_ref()?;
                state.cycle_filter_action(true)
            }

            (KeyCode::Char('['), KeyModifiers::NONE) => {
                let state = self.plugin_view.as_ref()?;
                state.cycle_filter_action(false)
            }

            (KeyCode::Char('c' | 'y'), KeyModifiers::NONE) => {
                let state = self.plugin_view.as_ref()?;
                state.copy_action()
            }

            (KeyCode::Char('r'), KeyModifiers::NONE) => {
                let state = self.plugin_view.as_ref()?;
                Some(state.refresh_action())
            }

            _ => {
                if let Some(state) = self.plugin_view.as_ref() {
                    _ = state.scroll.handle_scroll_key(key);
                }
                None
            }
        }
    }
}
