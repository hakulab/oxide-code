//! Fullscreen interactive plugin view state and keyboard dispatch.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppAction, FullscreenMode, PluginViewState, TopScrollState};
use crate::render::plugin_view_types::{CachedPluginView, CachedViewTab};

impl PluginViewState {
    pub(crate) fn new(
        plugin_name: String,
        command_name: String,
        view: CachedPluginView,
        last_args: String,
        rendered_viewport: (u16, u16),
        generation: u64,
    ) -> Self {
        Self {
            plugin_name,
            command_name,
            view,
            last_args,
            rendered_viewport,
            requested_viewport: None,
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

    pub(crate) fn refresh_action(&self) -> AppAction {
        let args = self
            .active_filter_index()
            .and_then(|idx| self.view.filters.get(idx))
            .map_or_else(|| self.last_args.clone(), |filter| filter.args.clone());
        self.invoke_action(args)
    }

    #[must_use]
    pub fn copy_text(&self) -> Option<String> {
        self.view.format_tab_text(self.active_tab)
    }

    pub(crate) fn copy_action(&self) -> Option<AppAction> {
        self.copy_text().map(AppAction::CopyToClipboard)
    }

    pub(crate) fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    pub(crate) fn page_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }

    pub(crate) fn scroll_to_top(&self) {
        self.scroll.scroll_to_top();
    }

    pub(crate) fn scroll_to_bottom(&self) {
        self.scroll.scroll_to_bottom();
    }

    #[must_use]
    pub(crate) fn needs_resize_refresh(&self, viewport: (u16, u16)) -> bool {
        self.requested_viewport.unwrap_or(self.rendered_viewport) != viewport
    }

    fn invoke_action(&self, args: String) -> AppAction {
        AppAction::InvokePluginCommand {
            plugin: self.plugin_name.clone(),
            command: self.command_name.clone(),
            args,
        }
    }
}

impl App {
    fn next_plugin_view_generation(&mut self) -> u64 {
        self.plugin_view_generation = self.plugin_view_generation.wrapping_add(1);
        self.plugin_view_generation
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
            || self.active_permission.is_some()
            || !self.queued_permissions.is_empty()
        {
            return;
        }
        let generation = self.next_plugin_view_generation();
        if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut()
            && state.plugin_name == plugin_name
            && state.command_name == command_name
        {
            state.active_tab = state.active_tab.min(view.tabs.len() - 1);
            state.view = view;
            state.last_args = args;
            state.rendered_viewport = viewport;
            state.requested_viewport = None;
            state.generation = generation;
            state.scroll.reset();
            return;
        }
        self.clear_overlay();
        self.last_click = None;
        self.composer.clear_trigger();
        self.set_fullscreen(FullscreenMode::PluginView(PluginViewState::new(
            plugin_name,
            command_name,
            view,
            args,
            viewport,
            generation,
        )));
    }

    /// Advances `state.generation` at spawn time so overlapping resizes drop stale responses.
    pub(crate) fn begin_plugin_view_resize(
        &mut self,
        viewport: (u16, u16),
    ) -> Option<(String, String, String, u64)> {
        let needs_refresh = matches!(
            self.fullscreen(),
            Some(FullscreenMode::PluginView(state)) if state.needs_resize_refresh(viewport)
        );
        if !needs_refresh {
            return None;
        }
        let generation = self.next_plugin_view_generation();
        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        state.generation = generation;
        state.requested_viewport = Some(viewport);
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
        if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut()
            && state.plugin_name == plugin_name
            && state.command_name == command_name
            && state.generation == expected_generation
        {
            state.requested_viewport = None;
        }
    }

    /// Drops stale generations or mismatched views, returning `false`. Preserves `active_tab` and
    /// clamps `scroll_offset`.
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
        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() else {
            return false;
        };
        if state.plugin_name != plugin_name
            || state.command_name != command_name
            || state.generation != expected_generation
        {
            return false;
        }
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
        true
    }

    pub(super) fn handle_plugin_view_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        match (key.code, key.modifiers) {
            (KeyCode::Tab | KeyCode::Right | KeyCode::Char('l'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.next_tab();
                }
                None
            }

            (KeyCode::BackTab, _) | (KeyCode::Left | KeyCode::Char('h'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.prev_tab();
                }
                None
            }

            (KeyCode::Char(ch @ '1'..='9'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.select_tab(usize::from((ch as u8) - b'1'));
                }
                None
            }

            (KeyCode::Char('t' | 'f' | ']'), KeyModifiers::NONE) => {
                let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref() else {
                    return None;
                };
                state.cycle_filter_action(true)
            }

            (KeyCode::Char('['), KeyModifiers::NONE) => {
                let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref() else {
                    return None;
                };
                state.cycle_filter_action(false)
            }

            (KeyCode::Char('c' | 'y'), KeyModifiers::NONE) => {
                let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref() else {
                    return None;
                };
                state.copy_action()
            }

            (KeyCode::Char('r'), KeyModifiers::NONE) => {
                let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_ref() else {
                    return None;
                };
                Some(state.refresh_action())
            }

            (KeyCode::Down | KeyCode::Char('j'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.scroll_by(1, false);
                }
                None
            }

            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.scroll_by(1, true);
                }
                None
            }

            (KeyCode::PageDown, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    let step = state.page_step();
                    state.scroll_by(step, false);
                }
                None
            }

            (KeyCode::PageUp, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    let step = state.page_step();
                    state.scroll_by(step, true);
                }
                None
            }

            (KeyCode::Home, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.scroll_to_top();
                }
                None
            }

            (KeyCode::End, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() {
                    state.scroll_to_bottom();
                }
                None
            }

            (KeyCode::Esc | KeyCode::Char('q'), KeyModifiers::NONE) => {
                _ = self.take_fullscreen();
                self.last_click = None;
                None
            }

            _ => None,
        }
    }
}
