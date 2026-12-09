//! Fullscreen searchable `/resume` session picker state and key handling.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::session::{SessionStore, SessionSummary};

use super::events::messages_to_transcript_entries;
use super::{App, AppAction, FullscreenMode, ResumeState};

/// Number of recent active messages loaded for the `/resume` preview pane.
const RESUME_PREVIEW_LIMIT: usize = 12;

/// Default number of rows jumped by `PageUp` / `PageDown` in `/resume` before the first render.
const DEFAULT_RESUME_PAGE_SIZE: usize = 5;

/// Outcome of handling a key event or footer action inside [`ResumeState`].
pub(super) enum ResumeOutcome {
    /// Keep the picker open without emitting an [`AppAction`].
    Continue,
    /// Close the picker without emitting an [`AppAction`].
    Close,
    /// Close the picker and emit an [`AppAction`].
    Action(AppAction),
}

impl ResumeState {
    /// Creates a new [`ResumeState`] scoped to `cwd` when known, or all projects otherwise.
    #[must_use]
    pub fn new(sessions: Vec<SessionSummary>, cwd: Option<&str>) -> Self {
        Self {
            sessions,
            query: String::new(),
            selected: 0,
            all_projects: cwd.is_none(),
            show_preview: false,
            preview_session_id: None,
            preview_entries: Vec::new(),
            preview_scroll: Cell::new(0),
            list_page_size: Cell::new(DEFAULT_RESUME_PAGE_SIZE),
            confirm_delete: None,
            renaming: None,
            notice: None,
        }
    }

    /// Returns sessions matching the active project scope and search query.
    ///
    /// Multi-token case-insensitive substring matching is applied over `title`, `id`, `model`, and
    /// `working_dir`. Title hits are ranked ahead of metadata-only hits while preserving recency
    /// order within each tier.
    #[must_use]
    pub fn filtered_sessions<'a>(&'a self, cwd: Option<&str>) -> Vec<&'a SessionSummary> {
        let scoped = self.sessions.iter().filter(|session| {
            self.all_projects || cwd.is_none_or(|dir| session.working_dir == dir)
        });

        let tokens: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        if tokens.is_empty() {
            return scoped.collect();
        }

        let mut title_hits = Vec::new();
        let mut meta_hits = Vec::new();
        for session in scoped {
            let title = session.title.to_lowercase();
            let id = session.id.to_lowercase();
            let model = session.model.to_lowercase();
            let dir = session.working_dir.to_lowercase();

            let matches_all = tokens.iter().all(|tok| {
                title.contains(tok) || id.contains(tok) || model.contains(tok) || dir.contains(tok)
            });
            if !matches_all {
                continue;
            }

            if tokens.iter().any(|tok| title.contains(tok)) {
                title_hits.push(session);
            } else {
                meta_hits.push(session);
            }
        }

        title_hits.extend(meta_hits);
        title_hits
    }

    /// Returns the currently highlighted session in the filtered list, if any.
    #[must_use]
    pub fn selected_session<'a>(&'a self, cwd: Option<&str>) -> Option<&'a SessionSummary> {
        let filtered = self.filtered_sessions(cwd);
        if filtered.is_empty() {
            None
        } else {
            filtered.get(self.selected.min(filtered.len() - 1)).copied()
        }
    }

    pub(super) fn handle_key(
        &mut self,
        key: KeyEvent,
        cwd: Option<&str>,
        active_session_id: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> ResumeOutcome {
        if self.renaming.is_some() {
            self.handle_rename_key(key, cwd, store);
            return ResumeOutcome::Continue;
        }

        if self.confirm_delete.is_some() {
            self.handle_delete_key(key, cwd, store);
            return ResumeOutcome::Continue;
        }

        self.notice = None;

        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => {
                self.move_selection(-1, cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Down, KeyModifiers::NONE) => {
                self.move_selection(1, cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::PageUp, KeyModifiers::NONE) => {
                let step = self.list_page_size.get().max(1);
                self.move_selection(-step.cast_signed(), cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::PageDown, KeyModifiers::NONE) => {
                let step = self.list_page_size.get().max(1);
                self.move_selection(step.cast_signed(), cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Tab, KeyModifiers::NONE) => {
                self.toggle_scope(cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                self.toggle_preview(cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Enter, KeyModifiers::NONE) => self.confirm_selected(cwd),

            (KeyCode::Char('f'), KeyModifiers::CONTROL) => self.fork_selected(cwd),

            (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                self.start_rename(cwd);
                ResumeOutcome::Continue
            }

            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::Delete, KeyModifiers::NONE) => {
                self.request_delete(cwd, active_session_id);
                ResumeOutcome::Continue
            }

            (KeyCode::Esc, KeyModifiers::NONE) => {
                if self.query.is_empty() {
                    ResumeOutcome::Close
                } else {
                    self.query.clear();
                    self.selected = 0;
                    self.refresh_preview(cwd, store);
                    ResumeOutcome::Continue
                }
            }

            (KeyCode::Backspace, KeyModifiers::NONE) => {
                self.query.pop();
                self.selected = 0;
                self.refresh_preview(cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Char(ch), modifiers)
                if !modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                self.query.push(ch);
                self.selected = 0;
                self.refresh_preview(cwd, store);
                ResumeOutcome::Continue
            }

            _ => ResumeOutcome::Continue,
        }
    }

    pub(super) fn confirm_selected(&self, cwd: Option<&str>) -> ResumeOutcome {
        self.selected_session(cwd)
            .map_or(ResumeOutcome::Continue, |session| {
                ResumeOutcome::Action(AppAction::SwitchSession(session.id.clone()))
            })
    }

    pub(super) fn fork_selected(&self, cwd: Option<&str>) -> ResumeOutcome {
        self.selected_session(cwd)
            .map_or(ResumeOutcome::Continue, |session| {
                ResumeOutcome::Action(AppAction::ForkSession(session.id.clone()))
            })
    }

    pub(super) fn toggle_scope(
        &mut self,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        self.all_projects = !self.all_projects;
        self.selected = 0;
        self.notice = None;
        self.refresh_preview(cwd, store);
    }

    pub(super) fn toggle_preview(
        &mut self,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        self.show_preview = !self.show_preview;
        self.notice = None;
        self.refresh_preview(cwd, store);
    }

    pub(super) fn start_rename(&mut self, cwd: Option<&str>) {
        if let Some((id, title)) = self
            .selected_session(cwd)
            .map(|session| (session.id.clone(), session.title.clone()))
        {
            self.notice = None;
            self.renaming = Some((id, title));
        }
    }

    pub(super) fn request_delete(&mut self, cwd: Option<&str>, active_session_id: Option<&str>) {
        if let Some(id) = self.selected_session(cwd).map(|session| session.id.clone()) {
            if active_session_id == Some(id.as_str()) {
                self.notice = Some("Cannot delete the active session.".to_owned());
            } else {
                self.notice = None;
                self.confirm_delete = Some(id);
            }
        }
    }

    pub(super) fn confirm_delete(
        &mut self,
        confirmed: bool,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        if !confirmed {
            self.confirm_delete = None;
            return;
        }
        let Some(id) = self.confirm_delete.take() else {
            return;
        };
        if let Some(store) = store {
            let result = store
                .lock()
                .map_err(|_| "session store lock poisoned".to_owned())
                .and_then(|guard| guard.delete_session(&id).map_err(|err| err.to_string()));
            if let Err(err) = result {
                self.notice = Some(format!("Delete failed: {err}"));
                return;
            }
        }
        self.sessions.retain(|s| s.id != id);
        let remaining = self.filtered_sessions(cwd).len();
        if remaining == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(remaining - 1);
        }
        if self.preview_session_id.as_deref() == Some(id.as_str()) {
            self.preview_session_id = None;
            self.preview_entries.clear();
            self.preview_scroll.set(0);
        }
        self.refresh_preview(cwd, store);
    }

    pub(super) fn move_selection(
        &mut self,
        delta: isize,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        let filtered_len = self.filtered_sessions(cwd).len();
        if filtered_len == 0 {
            self.selected = 0;
        } else if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = (self.selected + delta.unsigned_abs()).min(filtered_len - 1);
        }
        self.refresh_preview(cwd, store);
    }

    pub(super) fn select_row(
        &mut self,
        idx: usize,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> bool {
        if idx >= self.filtered_sessions(cwd).len() {
            return false;
        }
        self.notice = None;
        self.selected = idx;
        self.refresh_preview(cwd, store);
        true
    }

    pub(super) fn scroll_preview(&self, lines: u16, up: bool) {
        let current = self.preview_scroll.get();
        let next = if up {
            current.saturating_sub(lines)
        } else {
            current.saturating_add(lines)
        };
        self.preview_scroll.set(next);
    }

    pub(super) fn refresh_preview(
        &mut self,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        let selected_id = self.selected_session(cwd).map(|session| session.id.clone());

        if self.preview_session_id == selected_id {
            return;
        }

        self.preview_session_id.clone_from(&selected_id);
        self.preview_entries.clear();
        self.preview_scroll.set(0);

        let (Some(id), Some(store)) = (selected_id, store) else {
            return;
        };
        let Ok(guard) = store.lock() else {
            return;
        };
        let Ok(messages) = guard.load_recent_messages(&id, RESUME_PREVIEW_LIMIT) else {
            return;
        };

        self.preview_entries = messages_to_transcript_entries(&messages);
    }

    fn handle_rename_key(
        &mut self,
        key: KeyEvent,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.renaming = None;
            }

            (KeyCode::Enter, KeyModifiers::NONE) => {
                let Some((id, draft)) = self.renaming.take() else {
                    return;
                };
                let title = draft.trim().to_owned();
                if title.is_empty() {
                    return;
                }
                if let Some(store) = store {
                    let result = store
                        .lock()
                        .map_err(|_| "session store lock poisoned".to_owned())
                        .and_then(|guard| {
                            guard
                                .update_title(&id, &title)
                                .map_err(|err| err.to_string())
                        });
                    if let Err(err) = result {
                        self.notice = Some(format!("Rename failed: {err}"));
                        return;
                    }
                }
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) {
                    session.title = title;
                }
                self.refresh_preview(cwd, store);
            }

            (KeyCode::Backspace, KeyModifiers::NONE) => {
                if let Some((_, draft)) = self.renaming.as_mut() {
                    draft.pop();
                }
            }

            (KeyCode::Char(ch), modifiers)
                if !modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                if let Some((_, draft)) = self.renaming.as_mut() {
                    draft.push(ch);
                }
            }

            _ => {}
        }
    }

    fn handle_delete_key(
        &mut self,
        key: KeyEvent,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        match (key.code, key.modifiers) {
            (KeyCode::Char('y' | 'Y'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.confirm_delete(true, cwd, store);
            }

            (KeyCode::Char('n' | 'N'), KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Esc, KeyModifiers::NONE) => {
                self.confirm_delete(false, cwd, store);
            }

            _ => {}
        }
    }
}

impl App {
    /// Opens fullscreen `/resume` mode with an explicit list of session summaries.
    pub fn open_resume_picker(&mut self, sessions: Vec<SessionSummary>) {
        if self.is_busy() {
            self.push_system_message("Cannot resume session while the agent is busy.");
            return;
        }
        self.overlay = None;
        self.last_click = None;
        self.composer.clear_trigger();
        let cwd = self.session.cwd.as_deref();
        let mut state = ResumeState::new(sessions, cwd);
        state.refresh_preview(cwd, self.session.session_store.as_ref());
        self.fullscreen = Some(FullscreenMode::Resume(state));
    }

    pub(super) fn open_resume_from_store(&mut self) {
        if self.is_busy() {
            self.push_system_message("Cannot resume session while the agent is busy.");
            return;
        }
        let Some(store) = self.session.session_store.as_ref() else {
            self.push_system_message(
                "Session history is unavailable (no session store configured).",
            );
            return;
        };
        let result = store
            .lock()
            .map_err(|_| "session store lock poisoned".to_owned())
            .and_then(|guard| {
                guard
                    .list_session_summaries()
                    .map_err(|err| err.to_string())
            });
        match result {
            Ok(sessions) => self.open_resume_picker(sessions),
            Err(err) => self.push_system_message(format!("failed to load sessions: {err}")),
        }
    }

    pub(super) fn handle_resume_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
            return None;
        };
        let outcome = state.handle_key(
            key,
            self.session.cwd.as_deref(),
            self.session.session_id.as_deref(),
            self.session.session_store.as_ref(),
        );
        self.apply_resume_outcome(outcome)
    }

    pub(super) fn apply_resume_outcome(&mut self, outcome: ResumeOutcome) -> Option<AppAction> {
        match outcome {
            ResumeOutcome::Continue => None,
            ResumeOutcome::Close => {
                self.fullscreen = None;
                self.last_click = None;
                None
            }
            ResumeOutcome::Action(action) => {
                self.fullscreen = None;
                self.last_click = None;
                Some(action)
            }
        }
    }
}
