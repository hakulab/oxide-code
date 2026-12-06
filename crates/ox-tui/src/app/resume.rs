//! Fullscreen searchable `/resume` session picker state and key handling.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::message::{Message, Role};
use ox_core::session::SessionSummary;

use super::{App, AppAction, FullscreenMode, ResumeState, message_text};

/// Number of recent active messages loaded for the `/resume` preview pane.
const RESUME_PREVIEW_LIMIT: usize = 12;

/// Default number of rows jumped by `PageUp` / `PageDown` in `/resume` before the first render.
const DEFAULT_RESUME_PAGE_SIZE: usize = 5;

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
            preview_lines: Vec::new(),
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
        self.composer.active_trigger = None;
        self.composer.cached_trigger_files = None;
        let state = ResumeState::new(sessions, self.session.cwd.as_deref());
        self.fullscreen = Some(FullscreenMode::Resume(state));
        self.refresh_resume_preview();
    }

    pub(super) fn open_resume_from_store(&mut self) {
        if self.is_busy() {
            self.push_system_message("Cannot resume session while the agent is busy.");
            return;
        }
        let Some(store) = self.session.session_store.clone() else {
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
        let cwd = self.session.cwd.clone();

        let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
            return None;
        };

        // 1. Inline rename mode
        if state.renaming.is_some() {
            return self.handle_resume_rename_key(key);
        }

        // 2. Inline delete confirmation mode
        if state.confirm_delete.is_some() {
            return self.handle_resume_delete_key(key);
        }

        state.notice = None;
        let filtered_len = state.filtered_sessions(cwd.as_deref()).len();

        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => {
                self.move_resume_selection(-1, filtered_len);
                None
            }

            (KeyCode::Down, KeyModifiers::NONE) => {
                self.move_resume_selection(1, filtered_len);
                None
            }

            (KeyCode::PageUp, KeyModifiers::NONE) => {
                let step = state.list_page_size.get().max(1);
                self.move_resume_selection(-step.cast_signed(), filtered_len);
                None
            }

            (KeyCode::PageDown, KeyModifiers::NONE) => {
                let step = state.list_page_size.get().max(1);
                self.move_resume_selection(step.cast_signed(), filtered_len);
                None
            }

            (KeyCode::Tab, KeyModifiers::NONE) => {
                self.toggle_resume_scope();
                None
            }

            (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                self.toggle_resume_preview();
                None
            }

            (KeyCode::Enter, KeyModifiers::NONE) => self.confirm_resume_selected(),

            (KeyCode::Char('f'), KeyModifiers::CONTROL) => self.fork_resume_selected(),

            (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                self.start_resume_rename();
                None
            }

            (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                self.request_resume_delete();
                None
            }

            (KeyCode::Esc, KeyModifiers::NONE) => {
                if state.query.is_empty() {
                    self.fullscreen = None;
                    self.last_click = None;
                } else {
                    state.query.clear();
                    state.selected = 0;
                    self.refresh_resume_preview();
                }
                None
            }

            (KeyCode::Backspace, KeyModifiers::NONE) => {
                state.query.pop();
                state.selected = 0;
                self.refresh_resume_preview();
                None
            }

            (KeyCode::Char(ch), modifiers)
                if !modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                state.query.push(ch);
                state.selected = 0;
                self.refresh_resume_preview();
                None
            }

            _ => None,
        }
    }

    pub(super) fn confirm_resume_selected(&mut self) -> Option<AppAction> {
        let cwd = self.session.cwd.as_deref();
        let target_id = match self.fullscreen.as_ref() {
            Some(FullscreenMode::Resume(state)) => state
                .selected_session(cwd)
                .map(|session| session.id.clone()),
            _ => None,
        }?;
        self.fullscreen = None;
        self.last_click = None;
        Some(AppAction::SwitchSession(target_id))
    }

    pub(super) fn toggle_resume_scope(&mut self) {
        if let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() {
            state.all_projects = !state.all_projects;
            state.selected = 0;
            state.notice = None;
        }
        self.refresh_resume_preview();
    }

    pub(super) fn toggle_resume_preview(&mut self) {
        if let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() {
            state.show_preview = !state.show_preview;
            state.notice = None;
        }
        self.refresh_resume_preview();
    }

    pub(super) fn fork_resume_selected(&mut self) -> Option<AppAction> {
        let cwd = self.session.cwd.as_deref();
        let target_id = match self.fullscreen.as_ref() {
            Some(FullscreenMode::Resume(state)) => state
                .selected_session(cwd)
                .map(|session| session.id.clone()),
            _ => None,
        }?;
        self.fullscreen = None;
        self.last_click = None;
        Some(AppAction::ForkSession(target_id))
    }

    pub(super) fn start_resume_rename(&mut self) {
        let cwd = self.session.cwd.as_deref();
        if let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut()
            && let Some((id, title)) = state
                .selected_session(cwd)
                .map(|session| (session.id.clone(), session.title.clone()))
        {
            state.notice = None;
            state.renaming = Some((id, title));
        }
    }

    pub(super) fn request_resume_delete(&mut self) {
        let cwd = self.session.cwd.as_deref();
        let active_session_id = self.session.session_id.as_deref();
        if let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut()
            && let Some(id) = state
                .selected_session(cwd)
                .map(|session| session.id.clone())
        {
            if active_session_id == Some(id.as_str()) {
                state.notice = Some("Cannot delete the active session.".to_owned());
            } else {
                state.notice = None;
                state.confirm_delete = Some(id);
            }
        }
    }

    pub(super) fn confirm_resume_delete(&mut self, confirmed: bool) {
        let cwd = self.session.cwd.clone();
        let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
            return;
        };
        if !confirmed {
            state.confirm_delete = None;
            return;
        }
        let Some(id) = state.confirm_delete.take() else {
            return;
        };
        if let Some(store) = self.session.session_store.clone() {
            let result = store
                .lock()
                .map_err(|_| "session store lock poisoned".to_owned())
                .and_then(|guard| guard.delete_session(&id).map_err(|err| err.to_string()));
            if let Err(err) = result {
                state.notice = Some(format!("Delete failed: {err}"));
                return;
            }
        }
        state.sessions.retain(|s| s.id != id);
        let remaining = state.filtered_sessions(cwd.as_deref()).len();
        if remaining == 0 {
            state.selected = 0;
        } else {
            state.selected = state.selected.min(remaining - 1);
        }
        if state.preview_session_id.as_deref() == Some(id.as_str()) {
            state.preview_session_id = None;
            state.preview_lines.clear();
            state.preview_scroll.set(0);
        }
        self.refresh_resume_preview();
    }

    pub(super) fn move_resume_selection(&mut self, delta: isize, filtered_len: usize) {
        if let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() {
            if filtered_len == 0 {
                state.selected = 0;
            } else if delta < 0 {
                state.selected = state.selected.saturating_sub(delta.unsigned_abs());
            } else {
                state.selected = (state.selected + delta.unsigned_abs()).min(filtered_len - 1);
            }
        }
        self.refresh_resume_preview();
    }

    fn handle_resume_rename_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
            return None;
        };

        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => {
                state.renaming = None;
            }

            (KeyCode::Enter, KeyModifiers::NONE) => {
                let (id, draft) = state.renaming.take()?;
                let title = draft.trim().to_owned();
                if title.is_empty() {
                    return None;
                }
                if let Some(store) = self.session.session_store.clone() {
                    let result = store
                        .lock()
                        .map_err(|_| "session store lock poisoned".to_owned())
                        .and_then(|guard| {
                            guard
                                .update_title(&id, &title)
                                .map_err(|err| err.to_string())
                        });
                    if let Err(err) = result {
                        state.notice = Some(format!("Rename failed: {err}"));
                        return None;
                    }
                }
                if let Some(session) = state.sessions.iter_mut().find(|s| s.id == id) {
                    session.title = title;
                }
                self.refresh_resume_preview();
            }

            (KeyCode::Backspace, KeyModifiers::NONE) => {
                if let Some((_, draft)) = state.renaming.as_mut() {
                    draft.pop();
                }
            }

            (KeyCode::Char(ch), modifiers)
                if !modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                if let Some((_, draft)) = state.renaming.as_mut() {
                    draft.push(ch);
                }
            }

            _ => {}
        }

        None
    }

    fn handle_resume_delete_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        match (key.code, key.modifiers) {
            (KeyCode::Char('y' | 'Y'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.confirm_resume_delete(true);
            }

            (KeyCode::Char('n' | 'N'), KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Esc, KeyModifiers::NONE) => {
                self.confirm_resume_delete(false);
            }

            _ => {}
        }

        None
    }

    pub(super) fn refresh_resume_preview(&mut self) {
        let cwd = self.session.cwd.clone();
        let store = self.session.session_store.clone();
        let Some(FullscreenMode::Resume(state)) = self.fullscreen.as_mut() else {
            return;
        };

        let selected_id = state
            .selected_session(cwd.as_deref())
            .map(|session| session.id.clone());

        if state.preview_session_id == selected_id {
            return;
        }

        state.preview_session_id.clone_from(&selected_id);
        state.preview_lines.clear();
        state.preview_scroll.set(0);

        let (Some(id), Some(store)) = (selected_id, store) else {
            return;
        };
        let Ok(guard) = store.lock() else {
            return;
        };
        let Ok(messages) = guard.load_recent_messages(&id, RESUME_PREVIEW_LIMIT) else {
            return;
        };

        state.preview_lines = format_preview_messages(&messages);
    }
}

fn format_preview_messages(messages: &[Message]) -> Vec<String> {
    let mut lines = Vec::new();
    for msg in messages {
        let text = message_text(msg);
        if text.is_empty() {
            continue;
        }
        let prefix = match msg.role {
            Role::User => "You: ",
            Role::Assistant => "Assistant: ",
        };
        let mut msg_lines = text.lines();
        if let Some(first) = msg_lines.next() {
            lines.push(format!("{prefix}{first}"));
            for cont in msg_lines {
                lines.push(format!("  {cont}"));
            }
            lines.push(String::new());
        }
    }
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}
