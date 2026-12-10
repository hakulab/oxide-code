//! Fullscreen interactive plugin view state and keyboard dispatch.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppAction, FullscreenMode, PluginViewState};
use crate::render::plugin_view_types::{CachedPluginView, CachedViewTab};

/// Default page scroll step before the first rendered frame records the body viewport height.
const DEFAULT_PAGE_SCROLL_STEP: u16 = 10;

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
            generation,
            active_tab: 0,
            scroll_offset: 0,
            max_scroll: Cell::new(0),
            viewport_height: Cell::new(0),
        }
    }

    /// Returns the currently active tab, if any.
    #[must_use]
    pub fn active_tab(&self) -> Option<&CachedViewTab> {
        self.view.tabs.get(self.active_tab)
    }

    /// Returns the zero-based index of the active filter within [`CachedPluginView::filters`], if any.
    #[must_use]
    pub(crate) fn active_filter_index(&self) -> Option<usize> {
        let active_id = self.view.active_filter.as_deref()?;
        self.view
            .filters
            .iter()
            .position(|filter| filter.id == active_id)
    }

    /// Returns whether top-level filters can be cycled on the active tab.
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
            self.scroll_offset = 0;
        }
        true
    }

    pub(crate) fn next_tab(&mut self) {
        let count = self.view.tabs.len();
        if count <= 1 {
            return;
        }
        self.active_tab = (self.active_tab + 1) % count;
        self.scroll_offset = 0;
    }

    pub(crate) fn prev_tab(&mut self) {
        let count = self.view.tabs.len();
        if count <= 1 {
            return;
        }
        self.active_tab = (self.active_tab + count - 1) % count;
        self.scroll_offset = 0;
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

    pub(crate) fn scroll_by(&mut self, lines: u16, up: bool) {
        let has_layout = self.viewport_height.get() > 0;
        let max_scroll = self.max_scroll.get();
        let current = if has_layout {
            self.scroll_offset.min(max_scroll)
        } else {
            self.scroll_offset
        };
        self.scroll_offset = if up {
            current.saturating_sub(lines)
        } else {
            let next = current.saturating_add(lines);
            if has_layout {
                next.min(max_scroll)
            } else {
                next
            }
        };
    }

    pub(crate) fn page_step(&self) -> u16 {
        let height = self.viewport_height.get();
        if height > 0 {
            height.saturating_sub(2).max(1)
        } else {
            DEFAULT_PAGE_SCROLL_STEP
        }
    }

    pub(crate) fn scroll_to_top(&mut self) {
        self.scroll_offset = 0;
    }

    pub(crate) fn scroll_to_bottom(&mut self) {
        self.scroll_offset = if self.viewport_height.get() > 0 {
            self.max_scroll.get()
        } else {
            u16::MAX
        };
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

    /// Opens or updates a fullscreen interactive plugin view.
    ///
    /// If already displaying the same `(plugin_name, command_name)`, updates the payload in place
    /// while preserving `active_tab` (clamped to the new tab count), resetting `scroll_offset` to
    /// `0`, and advancing `generation`. Views with no tabs are ignored.
    pub fn open_plugin_view(
        &mut self,
        plugin_name: String,
        command_name: String,
        view: CachedPluginView,
        args: String,
        viewport: (u16, u16),
    ) {
        if view.tabs.is_empty() {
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
            state.generation = generation;
            state.scroll_offset = 0;
            return;
        }
        self.overlay = None;
        self.last_click = None;
        self.composer.clear_trigger();
        self.fullscreen = Some(FullscreenMode::PluginView(PluginViewState::new(
            plugin_name,
            command_name,
            view,
            args,
            viewport,
            generation,
        )));
    }

    /// Reserves a fresh monotonic generation for an outgoing resize refresh when an active plugin
    /// view's cached viewport differs from `viewport`.
    ///
    /// Advancing `state.generation` at spawn time ensures overlapping resizes drop older in-flight
    /// responses instead of letting an earlier response invalidate a newer one.
    pub(crate) fn begin_plugin_view_resize(
        &mut self,
        viewport: (u16, u16),
    ) -> Option<(String, String, String, u64)> {
        let needs_refresh = matches!(
            self.fullscreen(),
            Some(FullscreenMode::PluginView(state)) if state.rendered_viewport != viewport
        );
        if !needs_refresh {
            return None;
        }
        let generation = self.next_plugin_view_generation();
        let Some(FullscreenMode::PluginView(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        state.generation = generation;
        Some((
            state.plugin_name.clone(),
            state.command_name.clone(),
            state.last_args.clone(),
            generation,
        ))
    }

    /// Applies a resize-triggered plugin view refresh if the active view still matches
    /// `(plugin_name, command_name, expected_generation)`.
    ///
    /// Preserves `active_tab` and clamps `scroll_offset` to the refreshed line count.
    /// Returns `true` when applied, or `false` if dropped as stale.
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
        let vh = usize::from(state.viewport_height.get());
        let max_scroll = if vh > 0 {
            u16::try_from(new_line_count.saturating_sub(vh)).unwrap_or(u16::MAX)
        } else {
            u16::try_from(new_line_count.saturating_sub(1)).unwrap_or(u16::MAX)
        };
        state.scroll_offset = state.scroll_offset.min(max_scroll);
        state.view = view;
        state.last_args = args;
        state.rendered_viewport = viewport;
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
                self.fullscreen = None;
                self.last_click = None;
                None
            }

            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ox_core::test_support::TEST_MODEL;
    use ratatui::layout::Rect;
    use ratatui::text::Line;

    use crate::app::{App, AppAction, FullscreenMode, PluginViewState};
    use crate::render::hit_map::{HitMap, HitTarget, PluginViewFooterAction};
    use crate::render::plugin_view_types::{CachedPluginView, CachedViewTab, ViewFilter};
    use crate::test_support::{ctrl, key};

    fn sample_view(active_filter: Option<&str>, tab_count: usize) -> CachedPluginView {
        let tabs = (0..tab_count)
            .map(|idx| CachedViewTab {
                id: format!("tab-{idx}"),
                label: match idx {
                    0 => "Overview".into(),
                    1 => "Models".into(),
                    2 => "Context".into(),
                    _ => format!("Tab {idx}"),
                },
                scope_label: if idx == 2 {
                    Some("Current session".into())
                } else {
                    Some("Last 7 days".into())
                },
                filterable: idx < 2,
                lines: (0..20)
                    .map(|line_idx| Line::raw(format!("Tab {idx} line {line_idx}")))
                    .collect(),
            })
            .collect();

        CachedPluginView {
            title: "Usage & Context".into(),
            subtitle: None,
            filters: vec![
                ViewFilter {
                    id: "day".into(),
                    label: "24h".into(),
                    args: "day".into(),
                },
                ViewFilter {
                    id: "week".into(),
                    label: "7d".into(),
                    args: "week".into(),
                },
                ViewFilter {
                    id: "all".into(),
                    label: "All".into(),
                    args: "all".into(),
                },
            ],
            active_filter: active_filter.map(str::to_owned),
            footer: None,
            tabs,
            single_tab_shorthand: false,
        }
    }

    fn plugin_state(app: &App) -> &PluginViewState {
        match app.fullscreen() {
            Some(FullscreenMode::PluginView(state)) => state,
            other => panic!("expected FullscreenMode::PluginView, got {other:?}"),
        }
    }

    fn mouse_click(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn mouse_scroll(up: bool) -> MouseEvent {
        MouseEvent {
            kind: if up {
                MouseEventKind::ScrollUp
            } else {
                MouseEventKind::ScrollDown
            },
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn open_plugin_view_updates_in_place_preserving_clamped_tab_and_resetting_scroll() {
        let mut app = App::new(TEST_MODEL);
        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 3),
            "week".into(),
            (104, 25),
        );
        assert_eq!(plugin_state(&app).active_tab, 0);
        assert_eq!(plugin_state(&app).scroll_offset, 0);
        assert_eq!(plugin_state(&app).generation, 1);

        app.handle_key(key('3'));
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        assert_eq!(plugin_state(&app).active_tab, 2);
        assert_eq!(plugin_state(&app).scroll_offset, 2);

        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("all"), 2),
            "all".into(),
            (104, 25),
        );
        let state = plugin_state(&app);
        assert_eq!(state.active_tab, 1);
        assert_eq!(state.scroll_offset, 0);
        assert_eq!(state.generation, 2);
        assert_eq!(state.view.active_filter.as_deref(), Some("all"));

        app.open_plugin_view(
            "ox-other".into(),
            "other".into(),
            sample_view(None, 3),
            String::new(),
            (104, 25),
        );
        assert_eq!(plugin_state(&app).active_tab, 0);
        assert_eq!(plugin_state(&app).plugin_name, "ox-other");
    }

    #[test]
    fn resize_refresh_preserves_tab_and_clamped_scroll_and_drops_stale_generations() {
        let mut app = App::new(TEST_MODEL);
        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 3),
            "week".into(),
            (104, 25),
        );
        plugin_state(&app).viewport_height.set(10);
        plugin_state(&app).max_scroll.set(10);
        app.handle_key(key('2'));
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        assert_eq!(plugin_state(&app).active_tab, 1);
        assert_eq!(plugin_state(&app).scroll_offset, 3);

        let (_, _, _, gen_a) = app
            .begin_plugin_view_resize((90, 22))
            .expect("first resize should reserve a generation");
        let (_, _, _, gen_b) = app
            .begin_plugin_view_resize((80, 20))
            .expect("overlapping resize should reserve a newer generation");
        assert!(gen_b > gen_a);

        assert!(!app.apply_plugin_view_resize(
            "ox-stats",
            "stats",
            sample_view(Some("week"), 3),
            "week".into(),
            (90, 22),
            gen_a,
        ));
        assert_eq!(plugin_state(&app).rendered_viewport, (104, 25));

        assert!(app.apply_plugin_view_resize(
            "ox-stats",
            "stats",
            sample_view(Some("week"), 3),
            "week".into(),
            (80, 20),
            gen_b,
        ));
        let state = plugin_state(&app);
        assert_eq!(state.active_tab, 1);
        assert_eq!(state.scroll_offset, 3);
        assert_eq!(state.rendered_viewport, (80, 20));
        assert_eq!(state.generation, gen_b);

        let (_, _, _, gen_before_close) = app
            .begin_plugin_view_resize((70, 18))
            .expect("resize before close should reserve a generation");
        app.handle_key(key('q'));
        assert!(app.fullscreen().is_none());

        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("all"), 3),
            "all".into(),
            (104, 25),
        );
        assert!(plugin_state(&app).generation > gen_before_close);
        assert!(!app.apply_plugin_view_resize(
            "ox-stats",
            "stats",
            sample_view(Some("week"), 3),
            "week".into(),
            (70, 18),
            gen_before_close,
        ));
        assert_eq!(
            plugin_state(&app).view.active_filter.as_deref(),
            Some("all")
        );
    }

    #[test]
    fn open_plugin_view_ignores_empty_tabs() {
        let mut app = App::new(TEST_MODEL);
        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            CachedPluginView::default(),
            String::new(),
            (104, 25),
        );
        assert!(app.fullscreen().is_none());
    }

    #[test]
    fn tab_navigation_keys_cycle_wrap_jump_and_reset_scroll() {
        let mut app = App::new(TEST_MODEL);
        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 3),
            "week".into(),
            (104, 25),
        );

        app.handle_key(key('j'));
        assert_eq!(plugin_state(&app).scroll_offset, 1);

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(plugin_state(&app).active_tab, 1);
        assert_eq!(plugin_state(&app).scroll_offset, 0);

        app.handle_key(key('l'));
        assert_eq!(plugin_state(&app).active_tab, 2);

        app.handle_key(key(KeyCode::Right));
        assert_eq!(plugin_state(&app).active_tab, 0);

        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(plugin_state(&app).active_tab, 2);

        app.handle_key(key('h'));
        assert_eq!(plugin_state(&app).active_tab, 1);

        app.handle_key(key(KeyCode::Left));
        assert_eq!(plugin_state(&app).active_tab, 0);

        app.handle_key(key('3'));
        assert_eq!(plugin_state(&app).active_tab, 2);
        app.handle_key(key('9'));
        assert_eq!(plugin_state(&app).active_tab, 2);
        app.handle_key(key('1'));
        assert_eq!(plugin_state(&app).active_tab, 0);
    }

    #[test]
    fn filter_cycling_and_refresh_emit_invoke_plugin_command_only_when_allowed() {
        let mut app = App::new(TEST_MODEL);
        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 3),
            "week".into(),
            (104, 25),
        );

        assert_eq!(
            app.handle_key(key('t')),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "all".into(),
            })
        );
        assert_eq!(
            app.handle_key(key(']')),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "all".into(),
            })
        );
        assert_eq!(
            app.handle_key(key('[')),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "day".into(),
            })
        );
        assert_eq!(
            app.handle_key(key('r')),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "week".into(),
            })
        );

        app.handle_key(key('3'));
        assert_eq!(app.handle_key(key('t')), None);
        assert_eq!(app.handle_key(key(']')), None);
        assert_eq!(app.handle_key(key('[')), None);
        assert_eq!(
            app.handle_key(key('r')),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "week".into(),
            })
        );
    }

    #[test]
    fn scrolling_and_close_keys_update_state_cleanly() {
        let mut app = App::new(TEST_MODEL);
        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 2),
            "week".into(),
            (104, 25),
        );

        plugin_state(&app).viewport_height.set(12);
        plugin_state(&app).max_scroll.set(20);

        app.handle_key(key('j'));
        assert_eq!(plugin_state(&app).scroll_offset, 1);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(plugin_state(&app).scroll_offset, 2);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(plugin_state(&app).scroll_offset, 12);
        app.handle_key(key(KeyCode::End));
        assert_eq!(plugin_state(&app).scroll_offset, 20);
        app.handle_key(key('k'));
        assert_eq!(plugin_state(&app).scroll_offset, 19);
        app.handle_key(key(KeyCode::Up));
        assert_eq!(plugin_state(&app).scroll_offset, 18);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(plugin_state(&app).scroll_offset, 8);
        app.handle_key(key(KeyCode::Home));
        assert_eq!(plugin_state(&app).scroll_offset, 0);

        assert_eq!(app.handle_key(key('q')), None);
        assert!(app.fullscreen().is_none());

        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 2),
            "week".into(),
            (104, 25),
        );
        assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
        assert!(app.fullscreen().is_none());

        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 2),
            "week".into(),
            (104, 25),
        );
        assert_eq!(app.handle_key(ctrl('c')), None);
        assert!(app.fullscreen().is_none());
    }

    #[test]
    fn mouse_clicks_and_wheel_dispatch_tabs_filters_footer_and_scroll() {
        let mut app = App::new(TEST_MODEL);
        app.open_plugin_view(
            "ox-stats".into(),
            "stats".into(),
            sample_view(Some("week"), 3),
            "week".into(),
            (104, 25),
        );
        plugin_state(&app).viewport_height.set(10);
        plugin_state(&app).max_scroll.set(15);

        let mut hits = HitMap::default();
        hits.push(Rect::new(0, 0, 10, 1), HitTarget::PluginViewTab(0));
        hits.push(Rect::new(11, 0, 10, 1), HitTarget::PluginViewTab(1));
        hits.push(Rect::new(50, 0, 4, 1), HitTarget::PluginViewFilter(0));
        hits.push(
            Rect::new(0, 20, 8, 1),
            HitTarget::PluginViewAction(PluginViewFooterAction::CycleFilter),
        );
        hits.push(
            Rect::new(10, 20, 9, 1),
            HitTarget::PluginViewAction(PluginViewFooterAction::Refresh),
        );
        hits.push(
            Rect::new(21, 20, 9, 1),
            HitTarget::PluginViewAction(PluginViewFooterAction::Close),
        );
        app.set_hit_map(hits);

        assert_eq!(app.handle_mouse(mouse_scroll(false)), None);
        assert_eq!(plugin_state(&app).scroll_offset, 3);
        assert_eq!(app.handle_mouse(mouse_scroll(true)), None);
        assert_eq!(plugin_state(&app).scroll_offset, 0);

        assert_eq!(app.handle_mouse(mouse_click(12, 0)), None);
        assert_eq!(plugin_state(&app).active_tab, 1);

        assert_eq!(
            app.handle_mouse(mouse_click(51, 0)),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "day".into(),
            })
        );

        assert_eq!(
            app.handle_mouse(mouse_click(2, 20)),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "all".into(),
            })
        );
        assert_eq!(
            app.handle_mouse(mouse_click(12, 20)),
            Some(AppAction::InvokePluginCommand {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: "week".into(),
            })
        );
        assert_eq!(app.handle_mouse(mouse_click(22, 20)), None);
        assert!(app.fullscreen().is_none());
    }
}
