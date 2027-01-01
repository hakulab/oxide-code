//! Right-hand `/diff` side pane state, navigation, and key handling for [`App`].

use std::cell::Cell;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::dispatch::ChordStep;
use super::{App, AppAction, FocusTarget, NormalFocus, TopScrollState};
use crate::diff::{DiffFile, DiffScope, DiffSnapshot};
use crate::input::keymap::CommandId;
use crate::notices::{Notice, NoticeSeverity};

const DIFF_PANE_NOTICE_KEY: &str = "diff.pane";
const DIFF_NOTICE_TTL: Duration = Duration::from_secs(4);
pub(super) const DIFF_HSCROLL_STEP: u16 = 4;

#[derive(Debug, Default)]
pub struct DiffPaneState {
    pub scope: DiffScope,
    pub snapshot: Option<DiffSnapshot>,
    pub error: Option<String>,
    pub loading: bool,
    pub selected_file: usize,
    pub scroll: TopScrollState,
    scroll_x: Cell<u16>,
    max_scroll_x: Cell<u16>,
    pub(crate) last_render_wide: Cell<bool>,
    /// Monotonic generation incremented on each refresh to drop stale results.
    pub generation: u64,
    pub visible: bool,
}

impl DiffPaneState {
    #[must_use]
    pub fn selected_diff_file(&self) -> Option<&DiffFile> {
        self.snapshot
            .as_ref()
            .and_then(|snap| snap.files.get(self.selected_file))
    }

    #[must_use]
    pub fn file_count(&self) -> usize {
        self.snapshot.as_ref().map_or(0, |snap| snap.files.len())
    }

    /// Resets vertical and horizontal scroll offsets when the selected file changes.
    pub fn select_file(&mut self, index: usize) -> bool {
        let count = self.file_count();
        if count == 0 || index >= count {
            return false;
        }
        if self.selected_file != index {
            self.selected_file = index;
            self.reset_scroll();
        }
        true
    }

    /// Wraps around at both ends.
    pub fn step_file(&mut self, forward: bool) -> bool {
        let count = self.file_count();
        if count == 0 {
            return false;
        }
        let next = if forward {
            (self.selected_file + 1) % count
        } else {
            (self.selected_file + count - 1) % count
        };
        self.select_file(next)
    }

    #[must_use]
    pub fn scroll_x(&self) -> u16 {
        self.scroll_x.get()
    }

    #[must_use]
    pub fn max_scroll_x(&self) -> u16 {
        self.max_scroll_x.get()
    }

    pub fn scroll_x_by(&self, cols: u16, left: bool) {
        let max = self.max_scroll_x.get();
        let current = self.scroll_x.get().min(max);
        let next = if left {
            current.saturating_sub(cols)
        } else {
            current.saturating_add(cols).min(max)
        };
        self.scroll_x.set(next);
    }

    pub fn reset_scroll(&self) {
        self.scroll.reset();
        self.scroll_x.set(0);
        self.max_scroll_x.set(0);
    }

    pub(crate) fn record_horizontal_bounds(&self, max_scroll_x: u16) -> u16 {
        self.max_scroll_x.set(max_scroll_x);
        let clamped = self.scroll_x.get().min(max_scroll_x);
        self.scroll_x.set(clamped);
        clamped
    }

    pub(crate) fn record_layout_wide(&self, wide: bool) {
        self.last_render_wide.set(wide);
    }

    pub(crate) fn begin_refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        self.generation
    }

    /// Applies `result` if `generation` matches the latest request, returning `false` if stale.
    pub fn apply_refresh_result(
        &mut self,
        generation: u64,
        result: Result<DiffSnapshot, String>,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.loading = false;
        match result {
            Ok(snapshot) => {
                let previous_path = self.selected_diff_file().map(|f| f.path.clone());
                self.scope = snapshot.scope;
                self.error = None;
                let new_selected = previous_path
                    .as_deref()
                    .and_then(|path| snapshot.files.iter().position(|f| f.path == path))
                    .unwrap_or_else(|| {
                        if snapshot.files.is_empty() {
                            0
                        } else {
                            self.selected_file.min(snapshot.files.len() - 1)
                        }
                    });
                let path_changed = previous_path.as_deref()
                    != snapshot.files.get(new_selected).map(|f| f.path.as_str());
                self.selected_file = new_selected;
                if path_changed {
                    self.reset_scroll();
                }
                self.snapshot = Some(snapshot);
            }
            Err(err) => {
                self.error = Some(err);
                self.snapshot = None;
                self.selected_file = 0;
                self.reset_scroll();
            }
        }
        true
    }
}

impl App {
    #[must_use]
    pub const fn diff_pane(&self) -> Option<&DiffPaneState> {
        if self.diff_pane.visible {
            Some(&self.diff_pane)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn is_diff_pane_open(&self) -> bool {
        self.diff_pane.visible
    }

    #[must_use]
    pub fn is_diff_pane_focused(&self) -> bool {
        self.focus_target() == FocusTarget::Normal(NormalFocus::DiffPane)
    }

    pub(crate) fn show_diff_pane(&mut self, focus: bool) {
        if let Some(side) = self.side_chat.as_mut() {
            side.visible = false;
        }
        self.diff_pane.visible = true;
        if focus {
            self.set_normal_focus(NormalFocus::DiffPane);
        } else if matches!(self.normal_focus, NormalFocus::SideChat) {
            self.set_normal_focus(NormalFocus::Composer);
        }
    }

    pub fn open_diff_pane(&mut self, focus: bool) -> AppAction {
        self.show_diff_pane(focus);
        self.request_diff_refresh(false)
    }

    pub fn focus_diff_pane(&mut self) -> bool {
        if !self.diff_pane.visible {
            return false;
        }
        self.set_normal_focus(NormalFocus::DiffPane);
        true
    }

    pub const fn unfocus_diff_pane(&mut self) {
        if matches!(self.normal_focus, NormalFocus::DiffPane) {
            self.normal_focus = NormalFocus::Composer;
        }
    }

    pub const fn close_diff_pane(&mut self) {
        self.diff_pane.visible = false;
        self.diff_pane.loading = false;
        self.unfocus_diff_pane();
    }

    /// On narrow terminals where the pane was unfocused via `Esc`, the first toggle refocuses and
    /// refreshes it before a subsequent toggle closes it.
    pub fn toggle_diff_pane(&mut self) -> Option<AppAction> {
        if self.diff_pane.visible {
            if !self.diff_pane.last_render_wide.get() && !self.is_diff_pane_focused() {
                self.set_normal_focus(NormalFocus::DiffPane);
                return Some(self.request_diff_refresh(false));
            }
            self.close_diff_pane();
            None
        } else {
            Some(self.open_diff_pane(true))
        }
    }

    pub fn toggle_diff_scope(&mut self) -> AppAction {
        self.diff_pane.scope = self.diff_pane.scope.toggled();
        self.diff_pane.selected_file = 0;
        self.diff_pane.reset_scroll();
        self.request_diff_refresh(true)
    }

    pub(crate) fn begin_diff_refresh(&mut self) -> (DiffScope, u64) {
        let generation = self.diff_pane.begin_refresh();
        (self.diff_pane.scope, generation)
    }

    pub fn request_diff_refresh(&mut self, manual: bool) -> AppAction {
        let (scope, generation) = self.begin_diff_refresh();
        AppAction::RefreshDiff {
            scope,
            generation,
            manual,
        }
    }

    /// Drops stale generations and queues a transient notice when a `manual` refresh fails.
    pub fn apply_diff_refresh_result(
        &mut self,
        generation: u64,
        manual: bool,
        result: Result<DiffSnapshot, String>,
    ) {
        let err_for_notice = if manual {
            result.as_ref().err().cloned()
        } else {
            None
        };
        if !self.diff_pane.apply_refresh_result(generation, result) {
            return;
        }
        if let Some(err) = err_for_notice {
            self.upsert_notice(
                Notice::new(
                    DIFF_PANE_NOTICE_KEY,
                    NoticeSeverity::Warn,
                    format!("diff refresh: {err}"),
                )
                .queued_for(DIFF_NOTICE_TTL),
            );
        }
    }

    pub fn set_diff_snapshot(&mut self, snapshot: DiffSnapshot) {
        let generation = self.diff_pane.begin_refresh();
        self.diff_pane
            .apply_refresh_result(generation, Ok(snapshot));
    }

    pub(super) fn select_diff_file(&mut self, index: usize) {
        _ = self.diff_pane.select_file(index);
    }

    pub(super) fn scroll_diff_pane(&mut self, lines: u16, up: bool) {
        self.diff_pane.scroll.scroll_by(lines, up);
    }

    pub(super) fn handle_diff_pane_interrupt(&mut self) -> Option<AppAction> {
        self.unfocus_diff_pane();
        None
    }

    pub(super) fn handle_diff_pane_key(
        &mut self,
        key: KeyEvent,
        now: Instant,
    ) -> Option<AppAction> {
        match self.resolve_chord_step(key, now) {
            ChordStep::Exact(CommandId::ToggleDiffPane) => {
                self.close_diff_pane();
                return None;
            }
            ChordStep::Exact(CommandId::ToggleSideChat) => {
                return self.toggle_side_chat();
            }
            ChordStep::Exact(CommandId::DetachTask) => {
                return self
                    .can_detach_running_task()
                    .then_some(AppAction::DetachRunningTask);
            }
            ChordStep::Prefix | ChordStep::Cancelled => return None,
            ChordStep::Exact(_) | ChordStep::ExactAndPrefix { .. } | ChordStep::None { .. } => {}
        }

        self.handle_diff_pane_single_key(key)
    }

    fn handle_diff_pane_single_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.unfocus_diff_pane();
                None
            }
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.close_diff_pane();
                None
            }
            (KeyCode::Char('['), KeyModifiers::NONE) => {
                _ = self.diff_pane.step_file(false);
                None
            }
            (KeyCode::Char(']'), KeyModifiers::NONE) => {
                _ = self.diff_pane.step_file(true);
                None
            }
            (KeyCode::Left | KeyCode::Char('h'), KeyModifiers::NONE) => {
                self.diff_pane.scroll_x_by(DIFF_HSCROLL_STEP, true);
                None
            }
            (KeyCode::Right | KeyCode::Char('l'), KeyModifiers::NONE) => {
                self.diff_pane.scroll_x_by(DIFF_HSCROLL_STEP, false);
                None
            }
            (KeyCode::Char('0'), KeyModifiers::NONE) => {
                self.diff_pane.scroll_x.set(0);
                None
            }
            (KeyCode::Tab, KeyModifiers::NONE) | (KeyCode::BackTab, _) => {
                Some(self.toggle_diff_scope())
            }
            (KeyCode::Char('r'), KeyModifiers::NONE) => Some(self.request_diff_refresh(true)),
            _ => {
                _ = self.diff_pane.scroll.handle_scroll_key(key);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use ox_core::message::Message;

    use crate::app::{AppAction, SidePane};
    use crate::diff::{DiffFile, DiffFileStatus, DiffScope, DiffSnapshot};
    use crate::style::config::resolve_tui_config;
    use crate::test_support::{alt, ctrl, key, shift, test_app, type_text};

    fn make_snapshot(paths: &[&str], scope: DiffScope) -> DiffSnapshot {
        let files = paths
            .iter()
            .map(|p| DiffFile {
                path: (*p).to_owned(),
                status: DiffFileStatus::Modified,
                additions: 1,
                deletions: 0,
                patch: "@@ -1 +1 @@\n+line".into(),
            })
            .collect();
        DiffSnapshot::from_files("main".into(), None, scope, files, false)
    }

    #[test]
    fn slash_diff_and_ctrl_x_ctrl_d_toggle_diff_pane_and_refresh() {
        let mut app = test_app();
        assert!(!app.is_diff_pane_open());

        type_text(&mut app, "/diff");
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            action,
            Some(AppAction::RefreshDiff {
                scope: DiffScope::WorkingTree,
                manual: false,
                ..
            })
        ));
        assert!(app.is_diff_pane_open());
        assert!(app.is_diff_pane_focused());
        assert_eq!(app.active_side_pane(), Some(SidePane::Diff));

        assert_eq!(app.handle_key(ctrl('x')), None);
        assert_eq!(app.handle_key(ctrl('d')), None);
        assert!(!app.is_diff_pane_open());
        assert!(!app.is_diff_pane_focused());

        assert_eq!(app.handle_key(ctrl('x')), None);
        let reopened = app.handle_key(ctrl('d'));
        assert!(matches!(reopened, Some(AppAction::RefreshDiff { .. })));
        assert!(app.is_diff_pane_open());
        assert!(app.is_diff_pane_focused());
    }

    #[test]
    fn diff_pane_keys_handle_navigation_scope_toggle_manual_refresh_and_notices() {
        let mut app = test_app();
        let AppAction::RefreshDiff { generation, .. } = app.open_diff_pane(true) else {
            panic!("expected RefreshDiff");
        };
        app.apply_diff_refresh_result(
            generation,
            false,
            Ok(make_snapshot(&["a.rs", "b.rs"], DiffScope::WorkingTree)),
        );

        assert_eq!(app.diff_pane().expect("diff").selected_file, 0);
        assert_eq!(app.handle_key(key(KeyCode::Char(']'))), None);
        assert_eq!(app.diff_pane().expect("diff").selected_file, 1);
        assert_eq!(app.handle_key(key(KeyCode::Char('['))), None);
        assert_eq!(app.diff_pane().expect("diff").selected_file, 0);
        assert_eq!(app.handle_key(key(KeyCode::Char(']'))), None);
        assert_eq!(app.diff_pane().expect("diff").selected_file, 1);

        let stale_gen = generation.wrapping_sub(1);
        app.apply_diff_refresh_result(
            stale_gen,
            false,
            Ok(make_snapshot(&["stale.rs"], DiffScope::WorkingTree)),
        );
        assert_eq!(
            app.diff_pane()
                .expect("diff")
                .selected_diff_file()
                .expect("selected")
                .path,
            "b.rs"
        );

        let AppAction::RefreshDiff {
            generation: next_gen,
            scope,
            manual,
        } = app
            .handle_key(key(KeyCode::Tab))
            .expect("Tab must trigger scope refresh")
        else {
            panic!("expected RefreshDiff");
        };
        assert_eq!(scope, DiffScope::BranchVsMain);
        assert!(manual);

        app.apply_diff_refresh_result(next_gen, true, Err("Not a git repository".into()));
        assert!(
            app.notices()
                .iter()
                .any(|notice| notice.message.contains("Not a git repository")),
            "manual refresh error must enqueue a transient notice"
        );

        let refresh_action = app.handle_key(key(KeyCode::Char('r')));
        assert!(matches!(
            refresh_action,
            Some(AppAction::RefreshDiff { manual: true, .. })
        ));
    }

    #[test]
    fn switching_between_diff_pane_and_side_chat_preserves_side_chat_state() {
        let mut app = test_app().with_messages(vec![Message::user("hello")]);
        app.open_side_chat(None, "Review".into(), app.messages().to_vec(), 1);
        assert_eq!(app.active_side_pane(), Some(SidePane::Chat));

        _ = app.open_diff_pane(true);
        assert_eq!(app.active_side_pane(), Some(SidePane::Diff));
        assert!(app.side_chat().is_some());

        assert_eq!(app.handle_key(alt('s')), None);
        assert_eq!(app.active_side_pane(), Some(SidePane::Chat));
        assert!(!app.is_diff_pane_open());
        assert!(app.is_side_chat_focused());
    }

    #[test]
    fn tui_config_parses_layout_diff_pane_default_open_flag() {
        let overrides: toml::Table = toml::from_str("[layout]\ndiff_pane = true\n").expect("toml");
        let resolved = resolve_tui_config(None, None, &overrides).expect("resolve");
        assert!(resolved.layout.diff_pane);

        let defaults = resolve_tui_config(None, None, &toml::Table::new()).expect("defaults");
        assert!(!defaults.layout.diff_pane);
    }

    #[test]
    fn capital_g_scrolls_to_bottom_with_or_without_shift() {
        for event in [key('G'), shift('G')] {
            let mut app = test_app();
            _ = app.open_diff_pane(true);
            _ = app.diff_pane.scroll.record_viewport(20, 200);

            assert_eq!(app.handle_key(event), None, "{event:?}");
            assert_eq!(app.diff_pane.scroll.offset(), 200, "{event:?}");
        }
    }

    #[test]
    fn upward_scroll_after_shrinking_max_scroll_moves_immediately() {
        let diff = super::DiffPaneState::default();
        _ = diff.scroll.record_viewport(20, 200);
        diff.scroll.scroll_by(200, false);
        assert_eq!(diff.scroll.offset(), 200);

        let clamped = diff.scroll.record_viewport(20, 10);
        assert_eq!(clamped, 10);

        diff.scroll.scroll_by(1, true);
        assert_eq!(diff.scroll.offset(), 9);
    }

    #[test]
    fn horizontal_scroll_clamps_to_bounds_and_resets_when_shrunk() {
        let diff = super::DiffPaneState::default();
        assert_eq!(diff.record_horizontal_bounds(20), 0);
        diff.scroll_x_by(12, false);
        assert_eq!(diff.scroll_x(), 12);

        diff.scroll_x_by(100, false);
        assert_eq!(diff.scroll_x(), 20);

        assert_eq!(diff.record_horizontal_bounds(6), 6);
        assert_eq!(diff.scroll_x(), 6);

        diff.scroll_x_by(4, true);
        assert_eq!(diff.scroll_x(), 2);

        diff.reset_scroll();
        assert_eq!(diff.scroll.offset(), 0);
        assert_eq!(diff.scroll_x(), 0);
        assert_eq!(diff.max_scroll_x(), 0);
    }

    #[test]
    fn apply_refresh_result_preserves_scroll_x_for_same_path_and_resets_on_change_or_error() {
        let mut diff = super::DiffPaneState::default();
        let gen1 = diff.begin_refresh();
        assert!(diff.apply_refresh_result(
            gen1,
            Ok(make_snapshot(&["a.rs", "b.rs"], DiffScope::WorkingTree)),
        ));
        assert!(diff.select_file(1));
        _ = diff.record_horizontal_bounds(20);
        diff.scroll_x_by(8, false);
        assert_eq!(diff.scroll_x(), 8);

        let gen2 = diff.begin_refresh();
        assert!(diff.apply_refresh_result(
            gen2,
            Ok(make_snapshot(
                &["c.rs", "b.rs", "a.rs"],
                DiffScope::WorkingTree
            )),
        ));
        assert_eq!(diff.selected_file, 1);
        assert_eq!(diff.scroll_x(), 8);

        let gen3 = diff.begin_refresh();
        assert!(diff.apply_refresh_result(
            gen3,
            Ok(make_snapshot(&["c.rs", "a.rs"], DiffScope::WorkingTree)),
        ));
        assert_eq!(diff.scroll_x(), 0);
        assert_eq!(diff.max_scroll_x(), 0);

        _ = diff.record_horizontal_bounds(20);
        diff.scroll_x_by(4, false);
        assert_eq!(diff.scroll_x(), 4);

        let gen4 = diff.begin_refresh();
        assert!(diff.apply_refresh_result(gen4, Err("git failed".into())));
        assert_eq!(diff.scroll_x(), 0);
        assert_eq!(diff.max_scroll_x(), 0);
    }
}
