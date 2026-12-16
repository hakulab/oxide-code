//! Right-hand `/diff` side pane state, navigation, and key handling for [`App`].

use std::cell::Cell;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppAction, FocusTarget, NormalFocus, PendingChord};
use crate::diff::{DiffFile, DiffScope, DiffSnapshot};
use crate::input::keymap::{CommandId, KeyChord, KeyMatch};
use crate::notices::{Notice, NoticeSeverity};

const DIFF_PANE_NOTICE_KEY: &str = "diff.pane";
const DIFF_NOTICE_TTL: Duration = Duration::from_secs(4);
const DEFAULT_DIFF_PAGE_STEP: u16 = 10;

/// State of the right-hand `/diff` git inspector sidebar.
#[derive(Debug, Default)]
pub struct DiffPaneState {
    /// Active comparison scope (`WorkingTree` or `BranchVsMain`).
    pub scope: DiffScope,
    /// Most recently loaded Git diff snapshot, if any.
    pub snapshot: Option<DiffSnapshot>,
    /// Most recent Git diff error message, if any.
    pub error: Option<String>,
    /// Whether an asynchronous Git refresh is currently in flight.
    pub loading: bool,
    /// Zero-based index of the selected file in `snapshot.files`.
    pub selected_file: usize,
    /// Top-anchored vertical scroll offset in lines for the selected file's unified diff.
    pub scroll_offset: u16,
    pub(crate) max_scroll: Cell<u16>,
    pub(crate) viewport_height: Cell<u16>,
    pub(crate) last_render_wide: Cell<bool>,
    /// Monotonic generation incremented on each refresh request to drop stale results.
    pub generation: u64,
    /// Whether the `/diff` side pane is currently open.
    pub visible: bool,
}

impl DiffPaneState {
    /// Returns the currently selected [`DiffFile`], if any.
    #[must_use]
    pub fn selected_diff_file(&self) -> Option<&DiffFile> {
        self.snapshot
            .as_ref()
            .and_then(|snap| snap.files.get(self.selected_file))
    }

    /// Returns the number of changed files in the current snapshot.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.snapshot.as_ref().map_or(0, |snap| snap.files.len())
    }

    /// Selects a file by zero-based index, resetting diff body scroll when it changes.
    pub fn select_file(&mut self, index: usize) -> bool {
        let count = self.file_count();
        if count == 0 || index >= count {
            return false;
        }
        if self.selected_file != index {
            self.selected_file = index;
            self.scroll_offset = 0;
        }
        true
    }

    /// Steps file selection forward (`forward = true`) or backward (`forward = false`), wrapping around.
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

    /// Scrolls the unified diff body up (`up = true`) or down (`up = false`) by `lines`.
    pub fn scroll_by(&mut self, lines: u16, up: bool) {
        let max = self.max_scroll.get();
        if up {
            self.scroll_offset = self.scroll_offset.saturating_sub(lines);
        } else {
            self.scroll_offset = self.scroll_offset.saturating_add(lines).min(max);
        }
    }

    /// Scrolls the unified diff body to the top (`0`).
    pub fn scroll_to_top(&mut self) {
        self.scroll_offset = 0;
    }

    /// Scrolls the unified diff body to the bottom (`max_scroll`).
    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = self.max_scroll.get();
    }

    /// Records the rendered viewport bounds for scrolling.
    pub(crate) fn record_viewport(&self, viewport_height: u16, max_scroll: u16) {
        self.viewport_height.set(viewport_height);
        self.max_scroll.set(max_scroll);
    }

    pub(crate) fn record_layout_wide(&self, wide: bool) {
        self.last_render_wide.set(wide);
    }

    fn page_scroll_step(&self) -> u16 {
        let vh = self.viewport_height.get();
        if vh == 0 {
            DEFAULT_DIFF_PAGE_STEP
        } else {
            vh.saturating_sub(2).max(1)
        }
    }

    /// Advances the refresh generation counter and marks the pane as loading.
    pub(crate) fn begin_refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.loading = true;
        self.generation
    }

    /// Applies an asynchronous Git refresh result if its generation matches the latest request.
    ///
    /// Returns `true` if the result was applied and `false` if it was stale.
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
                    self.scroll_offset = 0;
                }
                self.snapshot = Some(snapshot);
            }
            Err(err) => {
                self.error = Some(err);
                self.snapshot = None;
                self.selected_file = 0;
                self.scroll_offset = 0;
            }
        }
        true
    }
}

impl App {
    /// Returns the `/diff` side pane state when it is open.
    #[must_use]
    pub const fn diff_pane(&self) -> Option<&DiffPaneState> {
        if self.diff_pane.visible {
            Some(&self.diff_pane)
        } else {
            None
        }
    }

    /// Returns `true` when the `/diff` side pane is currently open.
    #[must_use]
    pub const fn is_diff_pane_open(&self) -> bool {
        self.diff_pane.visible
    }

    /// Returns `true` when the `/diff` side pane is the active keyboard focus target.
    #[must_use]
    pub fn is_diff_pane_focused(&self) -> bool {
        self.focus_target() == FocusTarget::Normal(NormalFocus::DiffPane)
    }

    /// Opens the `/diff` side pane, optionally focusing it, and returns an initial refresh action.
    pub fn open_diff_pane(&mut self, focus: bool) -> AppAction {
        if let Some(side) = self.side_chat.as_mut() {
            side.visible = false;
        }
        self.diff_pane.visible = true;
        if focus {
            self.normal_focus = NormalFocus::DiffPane;
        } else if matches!(self.normal_focus, NormalFocus::SideChat) {
            self.normal_focus = NormalFocus::Composer;
        }
        self.request_diff_refresh(false)
    }

    /// Focuses the `/diff` side pane if it is open, returning `true` on success.
    pub const fn focus_diff_pane(&mut self) -> bool {
        if !self.diff_pane.visible {
            return false;
        }
        self.normal_focus = NormalFocus::DiffPane;
        true
    }

    /// Returns keyboard focus from the `/diff` side pane to the main composer.
    pub const fn unfocus_diff_pane(&mut self) {
        if matches!(self.normal_focus, NormalFocus::DiffPane) {
            self.normal_focus = NormalFocus::Composer;
        }
    }

    /// Closes the `/diff` side pane and returns focus to the main composer.
    pub const fn close_diff_pane(&mut self) {
        self.diff_pane.visible = false;
        self.diff_pane.loading = false;
        self.unfocus_diff_pane();
    }

    /// Toggles the `/diff` side pane open (and focused) or closed.
    ///
    /// On narrow terminals where the pane was hidden via `Esc` while remaining open, re-focuses
    /// and refreshes the fullscreen view on the first toggle instead of silently closing it.
    pub fn toggle_diff_pane(&mut self) -> Option<AppAction> {
        if self.diff_pane.visible {
            if !self.diff_pane.last_render_wide.get() && !self.is_diff_pane_focused() {
                self.normal_focus = NormalFocus::DiffPane;
                return Some(self.request_diff_refresh(false));
            }
            self.close_diff_pane();
            None
        } else {
            Some(self.open_diff_pane(true))
        }
    }

    /// Switches between [`DiffScope::WorkingTree`] and [`DiffScope::BranchVsMain`] and refreshes.
    pub fn toggle_diff_scope(&mut self) -> AppAction {
        self.diff_pane.scope = self.diff_pane.scope.toggled();
        self.diff_pane.selected_file = 0;
        self.diff_pane.scroll_offset = 0;
        self.request_diff_refresh(true)
    }

    /// Starts a new asynchronous Git diff refresh and returns the [`AppAction`] to spawn it.
    pub fn request_diff_refresh(&mut self, manual: bool) -> AppAction {
        let generation = self.diff_pane.begin_refresh();
        AppAction::RefreshDiff {
            scope: self.diff_pane.scope,
            generation,
            manual,
        }
    }

    /// Applies an asynchronous Git diff refresh outcome to [`App`] and queues a transient notice
    /// via [`Notice::queued_for`] when a manual refresh fails.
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
            self.notices.upsert(
                Notice::new(
                    DIFF_PANE_NOTICE_KEY,
                    NoticeSeverity::Warn,
                    format!("diff refresh: {err}"),
                )
                .queued_for(DIFF_NOTICE_TTL),
            );
        }
    }

    /// Directly populates a [`DiffSnapshot`] in tests or synchronous callers.
    pub fn set_diff_snapshot(&mut self, snapshot: DiffSnapshot) {
        let generation = self.diff_pane.begin_refresh();
        self.diff_pane
            .apply_refresh_result(generation, Ok(snapshot));
    }

    pub(super) fn select_diff_file(&mut self, index: usize) {
        _ = self.diff_pane.select_file(index);
    }

    pub(super) fn scroll_diff_pane(&mut self, lines: u16, up: bool) {
        self.diff_pane.scroll_by(lines, up);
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
        let chord = KeyChord::from(&key);
        let mut candidate = self
            .pending_chord
            .take()
            .map_or_else(Vec::new, |pending| pending.chords);
        candidate.push(chord);

        match self.keymap.resolve_sequence(&candidate) {
            KeyMatch::Exact(CommandId::ToggleDiffPane) => {
                self.close_diff_pane();
                return None;
            }
            KeyMatch::Exact(CommandId::ToggleSideChat) => {
                return self.toggle_side_chat();
            }
            KeyMatch::Prefix => {
                self.pending_chord = Some(PendingChord {
                    chords: candidate,
                    started_at: now,
                });
                return None;
            }
            KeyMatch::Exact(_) | KeyMatch::ExactAndPrefix(_) | KeyMatch::None => {}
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
            (KeyCode::Left | KeyCode::Char('h'), KeyModifiers::NONE) => {
                _ = self.diff_pane.step_file(false);
                None
            }
            (KeyCode::Right | KeyCode::Char('l'), KeyModifiers::NONE) => {
                _ = self.diff_pane.step_file(true);
                None
            }
            (KeyCode::Tab, KeyModifiers::NONE) | (KeyCode::BackTab, _) => {
                Some(self.toggle_diff_scope())
            }
            (KeyCode::Char('r'), KeyModifiers::NONE) => Some(self.request_diff_refresh(true)),
            (KeyCode::Up, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.diff_pane.scroll_by(1, true);
                None
            }
            (KeyCode::Down, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.diff_pane.scroll_by(1, false);
                None
            }
            (KeyCode::PageUp, _) => {
                let step = self.diff_pane.page_scroll_step();
                self.diff_pane.scroll_by(step, true);
                None
            }
            (KeyCode::PageDown, _) => {
                let step = self.diff_pane.page_scroll_step();
                self.diff_pane.scroll_by(step, false);
                None
            }
            (KeyCode::Home, _) | (KeyCode::Char('g'), KeyModifiers::NONE) => {
                self.diff_pane.scroll_to_top();
                None
            }
            (KeyCode::End, _) | (KeyCode::Char('G'), KeyModifiers::SHIFT) => {
                self.diff_pane.scroll_to_bottom();
                None
            }
            _ => None,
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
    use crate::test_support::{alt, ctrl, key, test_app, type_text};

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
        assert_eq!(app.handle_key(key(KeyCode::Right)), None);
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
}
