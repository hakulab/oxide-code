//! Fullscreen searchable `/resume` session picker state and key handling.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::session::{
    ForkPoint, SessionEpoch, SessionStore, SessionSummary, SessionTreeNode, build_session_tree,
};

use super::events::messages_to_transcript_entries;
use super::{App, AppAction, FullscreenMode, ResumePreviewTarget, ResumeState, TranscriptEntry};
use crate::input::overlay::{clamp_move, handle_text_cursor_key};

/// Number of recent active messages loaded for a session in the `/resume` preview pane.
const RESUME_PREVIEW_LIMIT: usize = 12;

/// Maximum number of messages loaded for an archived epoch in the `/resume` preview pane.
const EPOCH_PREVIEW_LIMIT: usize = 100;

/// Default number of rows jumped by `PageUp` / `PageDown` in `/resume` before the first render.
const DEFAULT_RESUME_PAGE_SIZE: usize = 5;

/// A single visible row in the `/resume` collapsible history tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeRow<'a> {
    /// A persisted conversation session node.
    Session {
        /// Session summary metadata.
        summary: &'a SessionSummary,
        /// Nesting depth (`0` for roots).
        depth: usize,
        /// Index of the parent row in the visible list, or `None` for roots.
        parent_row: Option<usize>,
        /// Whether this session has child sessions or compacted epochs to expand.
        expandable: bool,
        /// Whether this session is currently expanded in the visible list.
        expanded: bool,
        /// Total number of descendant sessions under this session in the scoped tree.
        descendant_count: usize,
        /// Vertical continuation guides for ancestors at depths `1..depth`.
        ancestor_continuations: Vec<bool>,
        /// Whether this row is the last sibling under its parent.
        is_last_sibling: bool,
        /// Whether this row is shown only as dimmed ancestor context for a matching descendant
        /// during search.
        is_search_context: bool,
    },
    /// An archived pre-compaction epoch nested under its owning session.
    Epoch {
        /// Owning session summary.
        session: &'a SessionSummary,
        /// Archived epoch metadata (`!epoch.is_current`).
        epoch: &'a SessionEpoch,
        /// Nesting depth (`owning_session.depth + 1`).
        depth: usize,
        /// Index of the owning session row in the visible list.
        parent_row: usize,
        /// Vertical continuation guides for ancestors at depths `1..depth`.
        ancestor_continuations: Vec<bool>,
        /// Whether this epoch is the last child under its owning session.
        is_last_sibling: bool,
    },
}

impl ResumeRow<'_> {
    /// Returns the index of this row's parent in the visible row list, if any.
    #[must_use]
    pub const fn parent_row(&self) -> Option<usize> {
        match self {
            Self::Session { parent_row, .. } => *parent_row,
            Self::Epoch { parent_row, .. } => Some(*parent_row),
        }
    }
}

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
            query_cursor: 0,
            selected: 0,
            all_projects: cwd.is_none(),
            show_preview: false,
            expanded_sessions: HashSet::new(),
            cached_epochs: HashMap::new(),
            preview_target: None,
            preview_entries: Vec::new(),
            preview_scroll: Cell::new(0),
            list_page_size: Cell::new(DEFAULT_RESUME_PAGE_SIZE),
            confirm_delete: None,
            renaming: None,
            rename_cursor: 0,
            notice: None,
        }
    }

    /// Builds visible rows for the active project scope, search query, and fold state.
    ///
    /// When `query` is empty, sessions are arranged as a collapsible forest sorted by subtree
    /// recency (`subtree_updated_at DESC, id ASC`), with archived pre-compaction epochs nested
    /// under expanded compacted sessions. When `query` is non-empty, multi-token case-insensitive
    /// substring matching is applied over `title`, `id`, `model`, and `working_dir`, including
    /// dimmed ancestor chains for matching children without mutating [`Self::expanded_sessions`]
    /// and omitting epoch rows.
    #[must_use]
    pub fn visible_rows<'a>(&'a self, cwd: Option<&str>) -> Vec<ResumeRow<'a>> {
        let scoped_indices: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                self.all_projects || cwd.is_none_or(|dir| session.working_dir == dir)
            })
            .map(|(idx, _)| idx)
            .collect();
        if scoped_indices.is_empty() {
            return Vec::new();
        }

        let scoped_summaries: Vec<SessionSummary> = scoped_indices
            .iter()
            .map(|&idx| self.sessions[idx].clone())
            .collect();
        let tree = build_session_tree(&scoped_summaries);

        let mut children_by_tree: Vec<Vec<usize>> = vec![Vec::new(); tree.len()];
        let mut root_indices = Vec::new();
        for (tree_idx, node) in tree.iter().enumerate() {
            if let Some(parent_idx) = node.parent_index {
                children_by_tree[parent_idx].push(tree_idx);
            } else {
                root_indices.push(tree_idx);
            }
        }

        let tokens: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();

        if tokens.is_empty() {
            let mut rows = Vec::with_capacity(tree.len());
            for &root_idx in &root_indices {
                self.emit_tree_rows(
                    root_idx,
                    None,
                    &tree,
                    &children_by_tree,
                    &scoped_indices,
                    &mut rows,
                );
            }
            return rows;
        }

        self.build_search_rows(
            &tokens,
            &tree,
            &children_by_tree,
            &root_indices,
            &scoped_indices,
        )
    }

    /// Returns visible session rows matching the active project scope and search query, excluding
    /// nested epoch rows.
    #[must_use]
    pub fn filtered_sessions<'a>(&'a self, cwd: Option<&str>) -> Vec<&'a SessionSummary> {
        self.visible_rows(cwd)
            .into_iter()
            .filter_map(|row| match row {
                ResumeRow::Session { summary, .. } => Some(summary),
                ResumeRow::Epoch { .. } => None,
            })
            .collect()
    }

    /// Returns the currently highlighted visible row, if any.
    #[must_use]
    pub fn selected_row<'a>(&'a self, cwd: Option<&str>) -> Option<ResumeRow<'a>> {
        let rows = self.visible_rows(cwd);
        if rows.is_empty() {
            None
        } else {
            let idx = self.selected.min(rows.len() - 1);
            rows.into_iter().nth(idx)
        }
    }

    /// Returns the currently highlighted session, or `None` when the list is empty or an archived
    /// epoch row is selected.
    #[must_use]
    pub fn selected_session<'a>(&'a self, cwd: Option<&str>) -> Option<&'a SessionSummary> {
        match self.selected_row(cwd) {
            Some(ResumeRow::Session { summary, .. }) => Some(summary),
            Some(ResumeRow::Epoch { .. }) | None => None,
        }
    }

    fn emit_tree_rows<'a>(
        &'a self,
        tree_idx: usize,
        parent_row: Option<usize>,
        tree: &[SessionTreeNode],
        children_by_tree: &[Vec<usize>],
        scoped_indices: &[usize],
        out: &mut Vec<ResumeRow<'a>>,
    ) {
        let node = &tree[tree_idx];
        let summary = &self.sessions[scoped_indices[node.summary_index]];
        let expandable = node.has_children || summary.compaction_count > 0;
        let expanded = expandable && self.expanded_sessions.contains(&summary.id);
        let row_idx = out.len();

        out.push(ResumeRow::Session {
            summary,
            depth: node.depth,
            parent_row,
            expandable,
            expanded,
            descendant_count: node.descendant_count,
            ancestor_continuations: node.ancestor_continuations.clone(),
            is_last_sibling: node.is_last_sibling,
            is_search_context: false,
        });

        if !expanded {
            return;
        }

        let child_sessions = &children_by_tree[tree_idx];
        let archived_epochs: Vec<&'a SessionEpoch> = self
            .cached_epochs
            .get(&summary.id)
            .map(|epochs| epochs.iter().filter(|e| !e.is_current).collect())
            .unwrap_or_default();

        if !archived_epochs.is_empty() {
            let mut epoch_continuations = Vec::with_capacity(node.depth);
            if node.depth > 0 {
                epoch_continuations.extend_from_slice(&node.ancestor_continuations);
                epoch_continuations.push(!node.is_last_sibling);
            }
            let epoch_count = archived_epochs.len();
            for (pos, epoch) in archived_epochs.into_iter().enumerate() {
                let is_last = pos + 1 == epoch_count && child_sessions.is_empty();
                out.push(ResumeRow::Epoch {
                    session: summary,
                    epoch,
                    depth: node.depth + 1,
                    parent_row: row_idx,
                    ancestor_continuations: epoch_continuations.clone(),
                    is_last_sibling: is_last,
                });
            }
        }

        for &child_tree_idx in child_sessions {
            self.emit_tree_rows(
                child_tree_idx,
                Some(row_idx),
                tree,
                children_by_tree,
                scoped_indices,
                out,
            );
        }
    }

    fn build_search_rows<'a>(
        &'a self,
        tokens: &[String],
        tree: &[SessionTreeNode],
        children_by_tree: &[Vec<usize>],
        root_indices: &[usize],
        scoped_indices: &[usize],
    ) -> Vec<ResumeRow<'a>> {
        let mut match_tier: Vec<Option<u8>> = Vec::with_capacity(tree.len());
        for node in tree {
            let session = &self.sessions[scoped_indices[node.summary_index]];
            match_tier.push(session_match_tier(session, tokens));
        }

        let mut best_tier = match_tier.clone();
        for idx in (0..tree.len()).rev() {
            if let (Some(tier), Some(parent_idx)) = (best_tier[idx], tree[idx].parent_index) {
                best_tier[parent_idx] =
                    Some(best_tier[parent_idx].map_or(tier, |cur| cur.min(tier)));
            }
        }

        let mut matched_roots: Vec<usize> = root_indices
            .iter()
            .copied()
            .filter(|&idx| best_tier[idx].is_some())
            .collect();
        matched_roots.sort_by(|&a, &b| {
            let tier_a = best_tier[a].unwrap_or(u8::MAX);
            let tier_b = best_tier[b].unwrap_or(u8::MAX);
            let id_a = self.sessions[scoped_indices[tree[a].summary_index]]
                .id
                .as_str();
            let id_b = self.sessions[scoped_indices[tree[b].summary_index]]
                .id
                .as_str();
            tier_a
                .cmp(&tier_b)
                .then_with(|| {
                    Reverse(tree[a].subtree_updated_at).cmp(&Reverse(tree[b].subtree_updated_at))
                })
                .then_with(|| id_a.cmp(id_b))
        });

        let ctx = SearchTreeCtx {
            sessions: &self.sessions,
            tree,
            children_by_tree,
            scoped_indices,
            match_tier: &match_tier,
            best_tier: &best_tier,
        };
        let mut rows = Vec::new();
        let root_count = matched_roots.len();
        for (pos, root_idx) in matched_roots.into_iter().enumerate() {
            emit_search_rows(
                &ctx,
                root_idx,
                0,
                None,
                &[],
                pos + 1 == root_count,
                &mut rows,
            );
        }
        rows
    }

    fn expand_ancestors(&mut self, session_id: &str, store: Option<&Arc<Mutex<SessionStore>>>) {
        let mut current = Some(session_id.to_owned());
        let mut visited = HashSet::new();
        let mut compacted_ancestors = Vec::new();

        while let Some(id) = current {
            if !visited.insert(id.clone()) {
                break;
            }
            let Some(parent_id) = self
                .sessions
                .iter()
                .find(|s| s.id == id)
                .and_then(|s| s.parent_session_id.clone())
            else {
                break;
            };
            if let Some(parent) = self.sessions.iter().find(|s| s.id == parent_id) {
                self.expanded_sessions.insert(parent_id.clone());
                if parent.compaction_count > 0 {
                    compacted_ancestors.push(parent_id.clone());
                }
                current = Some(parent_id);
            } else {
                break;
            }
        }

        for ancestor_id in compacted_ancestors {
            self.ensure_epochs_loaded(&ancestor_id, store);
        }
    }

    fn ensure_epochs_loaded(&mut self, session_id: &str, store: Option<&Arc<Mutex<SessionStore>>>) {
        if self.cached_epochs.contains_key(session_id) {
            return;
        }
        let Some(store) = store else {
            return;
        };
        let Ok(guard) = store.lock() else {
            return;
        };
        if let Ok(epochs) = guard.list_session_epochs(session_id) {
            self.cached_epochs.insert(session_id.to_owned(), epochs);
        }
    }

    fn handle_key(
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

            (KeyCode::Right, KeyModifiers::NONE) => {
                self.expand_or_descend(cwd, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Left, KeyModifiers::NONE) => {
                self.collapse_or_ascend(cwd, store);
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
                    self.query_cursor = 0;
                    self.selected = 0;
                    self.refresh_preview(cwd, store);
                    ResumeOutcome::Continue
                }
            }

            _ => {
                self.query_cursor = self
                    .query
                    .floor_char_boundary(self.query_cursor.min(self.query.len()));
                if handle_text_cursor_key(&mut self.query, &mut self.query_cursor, key) {
                    self.selected = 0;
                    self.refresh_preview(cwd, store);
                }
                ResumeOutcome::Continue
            }
        }
    }

    fn expand_or_descend(&mut self, cwd: Option<&str>, store: Option<&Arc<Mutex<SessionStore>>>) {
        let action = {
            let rows = self.visible_rows(cwd);
            if rows.is_empty() {
                return;
            }
            let idx = self.selected.min(rows.len() - 1);
            match &rows[idx] {
                ResumeRow::Session {
                    summary,
                    expandable,
                    expanded,
                    ..
                } => {
                    if !*expandable {
                        None
                    } else if !*expanded {
                        if self.query.is_empty() {
                            Some(RightAction::Expand {
                                id: summary.id.clone(),
                                has_compactions: summary.compaction_count > 0,
                            })
                        } else {
                            None
                        }
                    } else if idx + 1 < rows.len() && rows[idx + 1].parent_row() == Some(idx) {
                        Some(RightAction::Select(idx + 1))
                    } else {
                        None
                    }
                }
                ResumeRow::Epoch { .. } => None,
            }
        };

        match action {
            Some(RightAction::Expand {
                id,
                has_compactions,
            }) => {
                self.expanded_sessions.insert(id.clone());
                if has_compactions {
                    self.ensure_epochs_loaded(&id, store);
                }
            }
            Some(RightAction::Select(next)) => {
                self.selected = next;
                self.refresh_preview(cwd, store);
            }
            None => {}
        }
    }

    fn collapse_or_ascend(&mut self, cwd: Option<&str>, store: Option<&Arc<Mutex<SessionStore>>>) {
        let action = {
            let rows = self.visible_rows(cwd);
            if rows.is_empty() {
                return;
            }
            let idx = self.selected.min(rows.len() - 1);
            match &rows[idx] {
                ResumeRow::Session {
                    summary,
                    expanded,
                    parent_row,
                    ..
                } => {
                    if *expanded && self.query.is_empty() {
                        Some(LeftAction::Collapse(summary.id.clone()))
                    } else {
                        parent_row.map(LeftAction::Select)
                    }
                }
                ResumeRow::Epoch { parent_row, .. } => Some(LeftAction::Select(*parent_row)),
            }
        };

        match action {
            Some(LeftAction::Collapse(id)) => {
                self.expanded_sessions.remove(&id);
            }
            Some(LeftAction::Select(parent_idx)) => {
                self.selected = parent_idx;
                self.refresh_preview(cwd, store);
            }
            None => {}
        }
    }

    pub(super) fn toggle_expand_row(
        &mut self,
        idx: usize,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> bool {
        let toggle = {
            let rows = self.visible_rows(cwd);
            let Some(row) = rows.get(idx) else {
                return false;
            };
            match row {
                ResumeRow::Session {
                    summary,
                    expandable: true,
                    expanded,
                    ..
                } if self.query.is_empty() => {
                    Some((summary.id.clone(), *expanded, summary.compaction_count > 0))
                }
                _ => None,
            }
        };

        self.notice = None;
        self.selected = idx;
        if let Some((id, was_expanded, has_compactions)) = toggle {
            if was_expanded {
                self.expanded_sessions.remove(&id);
            } else {
                self.expanded_sessions.insert(id.clone());
                if has_compactions {
                    self.ensure_epochs_loaded(&id, store);
                }
            }
        }
        self.refresh_preview(cwd, store);
        true
    }

    pub(super) fn confirm_selected(&self, cwd: Option<&str>) -> ResumeOutcome {
        match self.selected_row(cwd) {
            Some(ResumeRow::Session { summary, .. }) => {
                ResumeOutcome::Action(AppAction::SwitchSession(summary.id.clone()))
            }
            Some(ResumeRow::Epoch { session, epoch, .. }) => {
                ResumeOutcome::Action(fork_epoch_action(session, epoch))
            }
            None => ResumeOutcome::Continue,
        }
    }

    pub(super) fn fork_selected(&self, cwd: Option<&str>) -> ResumeOutcome {
        match self.selected_row(cwd) {
            Some(ResumeRow::Session { summary, .. }) => {
                ResumeOutcome::Action(AppAction::ForkSession {
                    session_id: summary.id.clone(),
                    at: ForkPoint::Head,
                    title: None,
                })
            }
            Some(ResumeRow::Epoch { session, epoch, .. }) => {
                ResumeOutcome::Action(fork_epoch_action(session, epoch))
            }
            None => ResumeOutcome::Continue,
        }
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
            self.rename_cursor = title.len();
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
        for session in &mut self.sessions {
            if session.parent_session_id.as_deref() == Some(id.as_str()) {
                session.parent_session_id = None;
            }
        }
        self.expanded_sessions.remove(&id);
        self.cached_epochs.remove(&id);

        let remaining = self.visible_rows(cwd).len();
        if remaining == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(remaining - 1);
        }

        let preview_deleted = match &self.preview_target {
            Some(ResumePreviewTarget::Session(sid)) => sid == &id,
            Some(ResumePreviewTarget::Epoch { session_id, .. }) => session_id == &id,
            None => false,
        };
        if preview_deleted {
            self.preview_target = None;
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
        let visible_len = self.visible_rows(cwd).len();
        self.selected = clamp_move(self.selected, delta, visible_len);
        self.refresh_preview(cwd, store);
    }

    pub(super) fn select_row(
        &mut self,
        idx: usize,
        cwd: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> bool {
        if idx >= self.visible_rows(cwd).len() {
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

    fn refresh_preview(&mut self, cwd: Option<&str>, store: Option<&Arc<Mutex<SessionStore>>>) {
        let selected_target = match self.selected_row(cwd) {
            Some(ResumeRow::Session { summary, .. }) => {
                Some(ResumePreviewTarget::Session(summary.id.clone()))
            }
            Some(ResumeRow::Epoch { session, epoch, .. }) => Some(ResumePreviewTarget::Epoch {
                session_id: session.id.clone(),
                epoch_index: epoch.epoch_index,
            }),
            None => None,
        };

        if self.preview_target == selected_target {
            return;
        }

        self.preview_target.clone_from(&selected_target);
        self.preview_entries.clear();
        self.preview_scroll.set(0);

        let (Some(target), Some(store)) = (selected_target, store) else {
            return;
        };

        match target {
            ResumePreviewTarget::Session(id) => {
                let Ok(guard) = store.lock() else {
                    return;
                };
                let Ok(messages) = guard.load_recent_messages(&id, RESUME_PREVIEW_LIMIT) else {
                    return;
                };
                self.preview_entries = messages_to_transcript_entries(&messages);
            }
            ResumePreviewTarget::Epoch {
                session_id,
                epoch_index,
            } => {
                let Some((start_seq, end_seq)) = self
                    .cached_epochs
                    .get(&session_id)
                    .and_then(|epochs| epochs.iter().find(|e| e.epoch_index == epoch_index))
                    .map(|epoch| (epoch.start_seq, epoch.end_seq))
                else {
                    return;
                };
                let Ok(guard) = store.lock() else {
                    return;
                };
                let Ok(messages) = guard.load_epoch_messages(&session_id, start_seq, end_seq)
                else {
                    return;
                };
                if messages.len() > EPOCH_PREVIEW_LIMIT {
                    let mut entries =
                        messages_to_transcript_entries(&messages[..EPOCH_PREVIEW_LIMIT]);
                    entries.push(TranscriptEntry::System(format!(
                        "Showing first {EPOCH_PREVIEW_LIMIT} of {} messages in this epoch.",
                        messages.len()
                    )));
                    self.preview_entries = entries;
                } else {
                    self.preview_entries = messages_to_transcript_entries(&messages);
                }
            }
        }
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
                self.rename_cursor = 0;
            }

            (KeyCode::Enter, KeyModifiers::NONE) => {
                let Some((id, draft)) = self.renaming.take() else {
                    return;
                };
                self.rename_cursor = 0;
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

            _ => {
                if let Some((_, draft)) = self.renaming.as_mut() {
                    self.rename_cursor =
                        draft.floor_char_boundary(self.rename_cursor.min(draft.len()));
                    _ = handle_text_cursor_key(draft, &mut self.rename_cursor, key);
                }
            }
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

struct SearchTreeCtx<'a, 'b> {
    sessions: &'a [SessionSummary],
    tree: &'b [SessionTreeNode],
    children_by_tree: &'b [Vec<usize>],
    scoped_indices: &'b [usize],
    match_tier: &'b [Option<u8>],
    best_tier: &'b [Option<u8>],
}

fn emit_search_rows<'a>(
    ctx: &SearchTreeCtx<'a, '_>,
    tree_idx: usize,
    depth: usize,
    parent_row: Option<usize>,
    ancestor_continuations: &[bool],
    is_last_sibling: bool,
    out: &mut Vec<ResumeRow<'a>>,
) {
    let node = &ctx.tree[tree_idx];
    let summary = &ctx.sessions[ctx.scoped_indices[node.summary_index]];
    let included_children: Vec<usize> = ctx.children_by_tree[tree_idx]
        .iter()
        .copied()
        .filter(|&child| ctx.best_tier[child].is_some())
        .collect();
    let has_included_children = !included_children.is_empty();
    let row_idx = out.len();

    out.push(ResumeRow::Session {
        summary,
        depth,
        parent_row,
        expandable: has_included_children,
        expanded: has_included_children,
        descendant_count: node.descendant_count,
        ancestor_continuations: ancestor_continuations.to_vec(),
        is_last_sibling,
        is_search_context: ctx.match_tier[tree_idx].is_none(),
    });

    if !has_included_children {
        return;
    }

    let mut next_continuations = Vec::with_capacity(depth);
    if depth > 0 {
        next_continuations.extend_from_slice(ancestor_continuations);
        next_continuations.push(!is_last_sibling);
    }

    let child_count = included_children.len();
    for (pos, child_idx) in included_children.into_iter().enumerate() {
        emit_search_rows(
            ctx,
            child_idx,
            depth + 1,
            Some(row_idx),
            &next_continuations,
            pos + 1 == child_count,
            out,
        );
    }
}

enum RightAction {
    Expand { id: String, has_compactions: bool },
    Select(usize),
}

enum LeftAction {
    Collapse(String),
    Select(usize),
}

fn fork_epoch_action(session: &SessionSummary, epoch: &SessionEpoch) -> AppAction {
    AppAction::ForkSession {
        session_id: session.id.clone(),
        at: ForkPoint::BeforeCompaction(epoch.end_seq),
        title: Some(epoch_fork_title(&session.title, epoch.epoch_index)),
    }
}

fn epoch_fork_title(parent_title: &str, epoch_index: usize) -> String {
    let trimmed = parent_title.trim();
    if trimmed.is_empty() {
        format!("Epoch {epoch_index}")
    } else {
        format!("{trimmed} (epoch {epoch_index})")
    }
}

fn session_match_tier(session: &SessionSummary, tokens: &[String]) -> Option<u8> {
    let title = session.title.to_lowercase();
    let id = session.id.to_lowercase();
    let model = session.model.to_lowercase();
    let dir = session.working_dir.to_lowercase();

    let matches_all = tokens.iter().all(|tok| {
        title.contains(tok) || id.contains(tok) || model.contains(tok) || dir.contains(tok)
    });
    if !matches_all {
        return None;
    }

    if tokens.iter().any(|tok| title.contains(tok)) {
        Some(0)
    } else {
        Some(1)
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
        let store = self.session.session_store.as_ref();
        let mut state = ResumeState::new(sessions, cwd);
        if let Some(active_id) = self.session.session_id.as_deref() {
            state.expand_ancestors(active_id, store);
        }
        state.refresh_preview(cwd, store);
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
