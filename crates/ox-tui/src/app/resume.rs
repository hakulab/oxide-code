//! Dockable searchable `/resume` session picker state and key handling.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::session::{
    ForkPoint, SessionArchiveFilter, SessionEpoch, SessionStore, SessionSummary, SessionTreeNode,
    build_session_tree, effective_archived_flags,
};
use ox_core::sqlite::now_millis;

use super::dispatch::is_help_shortcut;
use super::dock::PaneKind;
use super::events::messages_to_transcript_entries;
use super::types::NoticeSurface;
use super::{
    ARCHIVED_ANCESTOR_UNARCHIVE_WARN, App, AppAction, BUSY_COMMAND_NOTICE_KEY, LiveSessionBadge,
    LocalNotice, ResumePreviewTarget, ResumeState, TopScrollState, TranscriptEntry,
};
use crate::input::overlay::{clamp_move, handle_text_cursor_key};
use crate::notices::NoticeSeverity;

const RESUME_PREVIEW_LIMIT: usize = 12;

const EPOCH_PREVIEW_LIMIT: usize = 100;

const DEFAULT_RESUME_PAGE_SIZE: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeRow<'a> {
    Session {
        summary: &'a SessionSummary,
        /// `0` for roots.
        depth: usize,
        parent_row: Option<usize>,
        expandable: bool,
        expanded: bool,
        descendant_count: usize,
        /// Vertical continuation guides for ancestors at depths `1..depth`.
        ancestor_continuations: Vec<bool>,
        is_last_sibling: bool,
        /// Whether this session is effectively archived (directly or via an archived ancestor).
        is_archived: bool,
        /// Shown only as dimmed ancestor context for a matching descendant during search.
        is_search_context: bool,
    },
    Epoch {
        session: &'a SessionSummary,
        /// Archived epoch (`!epoch.is_current`).
        epoch: &'a SessionEpoch,
        depth: usize,
        parent_row: usize,
        /// Vertical continuation guides for ancestors at depths `1..depth`.
        ancestor_continuations: Vec<bool>,
        is_last_sibling: bool,
    },
}

impl ResumeRow<'_> {
    #[must_use]
    pub const fn parent_row(&self) -> Option<usize> {
        match self {
            Self::Session { parent_row, .. } => *parent_row,
            Self::Epoch { parent_row, .. } => Some(*parent_row),
        }
    }
}

pub(super) enum ResumeOutcome {
    Continue,
    Close,
    Action(AppAction),
}

enum ResumeTyping {
    None,
    Typed,
    Submitted,
}

impl ResumeState {
    /// Scopes to `cwd` when `Some`, or all projects when `None`.
    #[must_use]
    pub fn new(sessions: Vec<SessionSummary>, cwd: Option<&str>) -> Self {
        let cwd_scope = cwd.map(|dir| (dir.to_owned(), SessionStore::normalize_working_dir(dir)));
        Self {
            sessions,
            live_sessions: HashMap::new(),
            query: String::new(),
            query_cursor: 0,
            selected: 0,
            cwd_scope,
            all_projects: cwd.is_none(),
            archive_filter: SessionArchiveFilter::Active,
            show_preview: false,
            expanded_sessions: HashSet::new(),
            cached_epochs: HashMap::new(),
            preview_target: None,
            preview_entries: Vec::new(),
            preview_scroll: TopScrollState::new(),
            list_page_size: Cell::new(DEFAULT_RESUME_PAGE_SIZE),
            confirm_delete: None,
            renaming: None,
            rename_cursor: 0,
            notice: None,
        }
    }

    /// Merges live daemon sessions into this picker, updating [`Self::live_sessions`] badges and
    /// appending synthetic entries for ephemeral live sessions not present in SQLite.
    pub fn merge_live_sessions(&mut self, live: Vec<ox_daemon::DaemonSessionInfo>) {
        self.live_sessions.clear();
        let now = now_millis();
        for info in live {
            self.live_sessions.insert(
                info.session_id.clone(),
                LiveSessionBadge {
                    state: info.state,
                    attached_clients: info.attached_clients,
                },
            );
            if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == info.session_id) {
                if let Some(title) = info.title.filter(|t| !t.trim().is_empty()) {
                    existing.title = title;
                }
                if !info.model.is_empty() {
                    existing.model = info.model;
                }
                continue;
            }
            let title = info
                .title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "(live session)".to_owned());
            self.sessions.push(SessionSummary {
                id: info.session_id,
                title,
                model: info.model,
                working_dir: SessionStore::normalize_working_dir(&info.cwd),
                parent_session_id: None,
                created_at: now,
                updated_at: now,
                archived_at: None,
                message_count: 0,
                compaction_count: 0,
            });
        }
        let rows = self.visible_rows();
        if rows.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(rows.len() - 1);
        }
    }

    /// Empty query returns a collapsible forest sorted by `(subtree_updated_at DESC, id ASC)`
    /// with archived epochs under expanded sessions. Non-empty query applies multi-token
    /// case-insensitive substring search with dimmed ancestors and omits epoch rows.
    #[must_use]
    pub fn visible_rows(&self) -> Vec<ResumeRow<'_>> {
        let effectively_archived = effective_archived_flags(&self.sessions);
        let scoped_indices: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|&(idx, session)| {
                self.matches_archive_filter(effectively_archived[idx])
                    && self.matches_cwd_scope(&session.working_dir)
            })
            .map(|(idx, _)| idx)
            .collect();
        if scoped_indices.is_empty() {
            return Vec::new();
        }

        let scoped_summaries: Vec<&SessionSummary> = scoped_indices
            .iter()
            .map(|&idx| &self.sessions[idx])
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
            let ctx = TreeRowsCtx {
                tree: &tree,
                children_by_tree: &children_by_tree,
                scoped_indices: &scoped_indices,
                effectively_archived: &effectively_archived,
            };
            let mut rows = Vec::with_capacity(tree.len());
            for &root_idx in &root_indices {
                self.emit_tree_rows(&ctx, root_idx, None, &mut rows);
            }
            return rows;
        }

        self.build_search_rows(
            &tokens,
            &tree,
            &children_by_tree,
            &root_indices,
            &scoped_indices,
            &effectively_archived,
        )
    }

    /// Visible session rows only, excluding nested epoch rows.
    #[must_use]
    pub fn filtered_sessions(&self) -> Vec<&SessionSummary> {
        self.visible_rows()
            .into_iter()
            .filter_map(|row| match row {
                ResumeRow::Session { summary, .. } => Some(summary),
                ResumeRow::Epoch { .. } => None,
            })
            .collect()
    }

    #[must_use]
    pub fn selected_row(&self) -> Option<ResumeRow<'_>> {
        let rows = self.visible_rows();
        if rows.is_empty() {
            None
        } else {
            let idx = self.selected.min(rows.len() - 1);
            rows.into_iter().nth(idx)
        }
    }

    /// Returns `None` when the list is empty or an epoch row is selected.
    #[must_use]
    pub fn selected_session(&self) -> Option<&SessionSummary> {
        match self.selected_row() {
            Some(ResumeRow::Session { summary, .. }) => Some(summary),
            Some(ResumeRow::Epoch { .. }) | None => None,
        }
    }

    #[must_use]
    pub fn sessions_matching_archive_filter_count(&self) -> usize {
        effective_archived_flags(&self.sessions)
            .into_iter()
            .filter(|&is_archived| self.matches_archive_filter(is_archived))
            .count()
    }

    #[must_use]
    pub fn has_archived_sessions(&self) -> bool {
        self.sessions
            .iter()
            .any(|session| session.archived_at.is_some())
    }

    fn find_ancestor(
        &self,
        id: &str,
        mut pred: impl FnMut(&SessionSummary) -> bool,
    ) -> Option<&SessionSummary> {
        let mut current = self
            .sessions
            .iter()
            .find(|s| s.id == id)?
            .parent_session_id
            .as_deref();
        let mut visited = HashSet::new();
        _ = visited.insert(id);
        while let Some(parent_id) = current {
            if !visited.insert(parent_id) {
                return None;
            }
            let parent = self.sessions.iter().find(|s| s.id == parent_id)?;
            if pred(parent) {
                return Some(parent);
            }
            current = parent.parent_session_id.as_deref();
        }
        None
    }

    fn archived_ancestor_id(&self, id: &str) -> Option<&str> {
        self.find_ancestor(id, |parent| parent.archived_at.is_some())
            .map(|parent| parent.id.as_str())
    }

    fn is_ancestor_of(&self, ancestor_id: &str, descendant_id: &str) -> bool {
        self.find_ancestor(descendant_id, |parent| parent.id == ancestor_id)
            .is_some()
    }

    const fn matches_archive_filter(&self, is_archived: bool) -> bool {
        match self.archive_filter {
            SessionArchiveFilter::Active => !is_archived,
            SessionArchiveFilter::Archived => is_archived,
            SessionArchiveFilter::All => true,
        }
    }

    fn matches_cwd_scope(&self, working_dir: &str) -> bool {
        self.all_projects
            || self
                .cwd_scope
                .as_ref()
                .is_none_or(|(raw, normalized)| working_dir == raw || working_dir == normalized)
    }

    fn emit_tree_rows<'a>(
        &'a self,
        ctx: &TreeRowsCtx<'_>,
        tree_idx: usize,
        parent_row: Option<usize>,
        out: &mut Vec<ResumeRow<'a>>,
    ) {
        let node = &ctx.tree[tree_idx];
        let session_idx = ctx.scoped_indices[node.summary_index];
        let summary = &self.sessions[session_idx];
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
            is_archived: ctx.effectively_archived[session_idx],
            is_search_context: false,
        });

        if !expanded {
            return;
        }

        let child_sessions = &ctx.children_by_tree[tree_idx];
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
            self.emit_tree_rows(ctx, child_tree_idx, Some(row_idx), out);
        }
    }

    fn build_search_rows<'a>(
        &'a self,
        tokens: &[String],
        tree: &[SessionTreeNode],
        children_by_tree: &[Vec<usize>],
        root_indices: &[usize],
        scoped_indices: &[usize],
        effectively_archived: &[bool],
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
            effectively_archived,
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

    fn handle_key(
        &mut self,
        key: KeyEvent,
        active_session_id: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> (ResumeOutcome, ResumeTyping) {
        if self.renaming.is_some() {
            let typing = self.handle_rename_key(key, store);
            return (ResumeOutcome::Continue, typing);
        }

        if self.confirm_delete.is_some() {
            self.handle_delete_key(key, store);
            return (ResumeOutcome::Continue, ResumeTyping::None);
        }

        self.notice = None;

        let mut typing = ResumeTyping::None;
        let outcome = match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => {
                self.move_selection(-1, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Down, KeyModifiers::NONE) => {
                self.move_selection(1, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Right, KeyModifiers::NONE) => {
                self.expand_or_descend(store);
                ResumeOutcome::Continue
            }

            (KeyCode::Left, KeyModifiers::NONE) => {
                self.collapse_or_ascend(store);
                ResumeOutcome::Continue
            }

            (KeyCode::PageUp, KeyModifiers::NONE) => {
                let step = self.list_page_size.get().max(1);
                self.move_selection(-step.cast_signed(), store);
                ResumeOutcome::Continue
            }

            (KeyCode::PageDown, KeyModifiers::NONE) => {
                let step = self.list_page_size.get().max(1);
                self.move_selection(step.cast_signed(), store);
                ResumeOutcome::Continue
            }

            (KeyCode::Tab, KeyModifiers::NONE) => {
                self.toggle_scope(store);
                ResumeOutcome::Continue
            }

            (KeyCode::BackTab, _) => {
                self.cycle_archive_filter(store);
                ResumeOutcome::Continue
            }

            (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                self.toggle_preview(store);
                ResumeOutcome::Continue
            }

            (KeyCode::Enter, KeyModifiers::NONE) => self.confirm_selected(),

            (KeyCode::Char('f'), KeyModifiers::CONTROL) => self.fork_selected(),

            (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                self.start_rename();
                ResumeOutcome::Continue
            }

            (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                self.toggle_archive_selected(active_session_id, store);
                ResumeOutcome::Continue
            }

            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::Delete, KeyModifiers::NONE) => {
                self.request_delete(active_session_id);
                ResumeOutcome::Continue
            }

            (KeyCode::Esc, KeyModifiers::NONE) => {
                if self.query.is_empty() {
                    ResumeOutcome::Close
                } else {
                    self.query.clear();
                    self.query_cursor = 0;
                    self.selected = 0;
                    self.refresh_preview(store);
                    ResumeOutcome::Continue
                }
            }

            _ => {
                if handle_text_cursor_key(&mut self.query, &mut self.query_cursor, key) {
                    self.selected = 0;
                    self.refresh_preview(store);
                    typing = ResumeTyping::Typed;
                }
                ResumeOutcome::Continue
            }
        };
        (outcome, typing)
    }

    fn handle_rename_key(
        &mut self,
        key: KeyEvent,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> ResumeTyping {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.renaming = None;
                self.rename_cursor = 0;
                ResumeTyping::None
            }

            (KeyCode::Enter, KeyModifiers::NONE) => {
                let Some((id, draft)) = self.renaming.take() else {
                    return ResumeTyping::None;
                };
                self.rename_cursor = 0;
                let title = draft.trim().to_owned();
                if title.is_empty() {
                    return ResumeTyping::None;
                }
                if let Some(store) = store
                    && let Err(err) = with_session_store(store, |s| s.update_title(&id, &title))
                {
                    self.notice = Some(LocalNotice::new(
                        NoticeSeverity::Error,
                        format!("Rename failed: {err}"),
                    ));
                    return ResumeTyping::None;
                }
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) {
                    session.title = title;
                }
                self.refresh_preview(store);
                ResumeTyping::Submitted
            }

            _ => {
                if let Some((_, draft)) = self.renaming.as_mut()
                    && handle_text_cursor_key(draft, &mut self.rename_cursor, key)
                {
                    ResumeTyping::Typed
                } else {
                    ResumeTyping::None
                }
            }
        }
    }

    fn handle_delete_key(&mut self, key: KeyEvent, store: Option<&Arc<Mutex<SessionStore>>>) {
        match (key.code, key.modifiers) {
            (KeyCode::Char('y' | 'Y'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.confirm_delete(true, store);
            }

            (KeyCode::Char('n' | 'N'), KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Esc, KeyModifiers::NONE) => {
                self.confirm_delete(false, store);
            }

            _ => {}
        }
    }

    pub(super) fn confirm_delete(
        &mut self,
        confirmed: bool,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        if !confirmed {
            self.confirm_delete = None;
            return;
        }
        let Some(id) = self.confirm_delete.take() else {
            return;
        };
        if let Some(store) = store
            && let Err(err) = with_session_store(store, |s| s.delete_session(&id))
        {
            self.notice = Some(LocalNotice::new(
                NoticeSeverity::Error,
                format!("Delete failed: {err}"),
            ));
            return;
        }
        self.sessions.retain(|s| s.id != id);
        for session in &mut self.sessions {
            if session.parent_session_id.as_deref() == Some(id.as_str()) {
                session.parent_session_id = None;
            }
        }
        _ = self.expanded_sessions.remove(&id);
        _ = self.cached_epochs.remove(&id);

        let selected_target = self.clamp_selection_and_preview_target();

        let preview_deleted = match &self.preview_target {
            Some(ResumePreviewTarget::Session(sid)) => sid == &id,
            Some(ResumePreviewTarget::Epoch { session_id, .. }) => session_id == &id,
            None => false,
        };
        if preview_deleted {
            self.preview_target = None;
            self.preview_entries.clear();
            self.preview_scroll.reset();
        }
        self.apply_preview_target(selected_target, store);
    }

    pub(super) fn move_selection(
        &mut self,
        delta: isize,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        let (next_selected, selected_target) = {
            let rows = self.visible_rows();
            let next = clamp_move(self.selected, delta, rows.len());
            let target = rows.get(next).map(preview_target_for_row);
            (next, target)
        };
        self.selected = next_selected;
        self.apply_preview_target(selected_target, store);
    }

    pub(super) fn select_row(
        &mut self,
        idx: usize,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> bool {
        let selected_target = {
            let rows = self.visible_rows();
            let Some(row) = rows.get(idx) else {
                return false;
            };
            Some(preview_target_for_row(row))
        };
        self.notice = None;
        self.selected = idx;
        self.apply_preview_target(selected_target, store);
        true
    }

    fn expand_or_descend(&mut self, store: Option<&Arc<Mutex<SessionStore>>>) {
        let action = {
            let rows = self.visible_rows();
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
                        Some(RightAction::Select(
                            idx + 1,
                            preview_target_for_row(&rows[idx + 1]),
                        ))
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
                _ = self.expanded_sessions.insert(id.clone());
                if has_compactions {
                    self.ensure_epochs_loaded(&id, store);
                }
            }
            Some(RightAction::Select(next, target)) => {
                self.selected = next;
                self.apply_preview_target(Some(target), store);
            }
            None => {}
        }
    }

    fn collapse_or_ascend(&mut self, store: Option<&Arc<Mutex<SessionStore>>>) {
        let action = {
            let rows = self.visible_rows();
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
                        parent_row.map(|parent| {
                            LeftAction::Select(parent, preview_target_for_row(&rows[parent]))
                        })
                    }
                }
                ResumeRow::Epoch { parent_row, .. } => Some(LeftAction::Select(
                    *parent_row,
                    preview_target_for_row(&rows[*parent_row]),
                )),
            }
        };

        match action {
            Some(LeftAction::Collapse(id)) => {
                _ = self.expanded_sessions.remove(&id);
            }
            Some(LeftAction::Select(parent_idx, target)) => {
                self.selected = parent_idx;
                self.apply_preview_target(Some(target), store);
            }
            None => {}
        }
    }

    pub(super) fn toggle_expand_row(
        &mut self,
        idx: usize,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) -> bool {
        let toggle = {
            let rows = self.visible_rows();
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
                _ = self.expanded_sessions.remove(&id);
            } else {
                _ = self.expanded_sessions.insert(id.clone());
                if has_compactions {
                    self.ensure_epochs_loaded(&id, store);
                }
            }
        }
        self.refresh_preview(store);
        true
    }

    pub(super) fn toggle_scope(&mut self, store: Option<&Arc<Mutex<SessionStore>>>) {
        self.all_projects = !self.all_projects;
        self.selected = 0;
        self.notice = None;
        self.refresh_preview(store);
    }

    pub(super) fn cycle_archive_filter(&mut self, store: Option<&Arc<Mutex<SessionStore>>>) {
        self.archive_filter = match self.archive_filter {
            SessionArchiveFilter::Active => SessionArchiveFilter::Archived,
            SessionArchiveFilter::Archived => SessionArchiveFilter::All,
            SessionArchiveFilter::All => SessionArchiveFilter::Active,
        };
        self.selected = 0;
        self.notice = None;
        self.refresh_preview(store);
    }

    pub(super) fn toggle_preview(&mut self, store: Option<&Arc<Mutex<SessionStore>>>) {
        self.show_preview = !self.show_preview;
        self.notice = None;
        self.refresh_preview(store);
    }

    pub(super) fn scroll_preview(&self, lines: u16, up: bool) {
        self.preview_scroll.scroll_by(lines, up);
    }

    pub(super) fn confirm_selected(&self) -> ResumeOutcome {
        match self.selected_row() {
            Some(ResumeRow::Session { summary, .. }) => {
                ResumeOutcome::Action(AppAction::SwitchSession(summary.id.clone()))
            }
            Some(ResumeRow::Epoch { session, epoch, .. }) => {
                ResumeOutcome::Action(fork_epoch_action(session, epoch))
            }
            None => ResumeOutcome::Continue,
        }
    }

    pub(super) fn fork_selected(&self) -> ResumeOutcome {
        match self.selected_row() {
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

    pub(super) fn start_rename(&mut self) {
        if let Some((id, title)) = self
            .selected_session()
            .map(|session| (session.id.clone(), session.title.clone()))
        {
            self.notice = None;
            self.rename_cursor = title.len();
            self.renaming = Some((id, title));
        }
    }

    pub(super) fn toggle_archive_selected(
        &mut self,
        active_session_id: Option<&str>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        let Some((id, directly_archived)) = self
            .selected_session()
            .map(|session| (session.id.clone(), session.archived_at.is_some()))
        else {
            return;
        };
        let has_archived_ancestor = self.archived_ancestor_id(&id).is_some();
        let is_archived = directly_archived || has_archived_ancestor;

        if is_archived {
            if has_archived_ancestor {
                self.notice = Some(LocalNotice::new(
                    NoticeSeverity::Warn,
                    ARCHIVED_ANCESTOR_UNARCHIVE_WARN,
                ));
                return;
            }
        } else {
            if active_session_id == Some(id.as_str()) {
                self.notice = Some(LocalNotice::new(
                    NoticeSeverity::Warn,
                    "Cannot archive the active session.",
                ));
                return;
            }
            if active_session_id.is_some_and(|active| self.is_ancestor_of(&id, active)) {
                self.notice = Some(LocalNotice::new(
                    NoticeSeverity::Warn,
                    "Cannot archive an ancestor of the active session.",
                ));
                return;
            }
        }

        if let Some(store) = store {
            let result = if is_archived {
                with_session_store(store, |s| s.unarchive_session(&id))
            } else {
                with_session_store(store, |s| s.archive_session(&id))
            };
            if let Err(err) = result {
                let verb = if is_archived { "Unarchive" } else { "Archive" };
                self.notice = Some(LocalNotice::new(
                    NoticeSeverity::Error,
                    format!("{verb} failed: {err}"),
                ));
                return;
            }
        }

        if let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) {
            session.archived_at = if is_archived {
                None
            } else {
                Some(now_millis())
            };
        }
        self.notice = None;

        let selected_target = self.clamp_selection_and_preview_target();
        self.apply_preview_target(selected_target, store);
    }

    pub(super) fn request_delete(&mut self, active_session_id: Option<&str>) {
        if let Some(id) = self.selected_session().map(|session| session.id.clone()) {
            if active_session_id == Some(id.as_str()) {
                self.notice = Some(LocalNotice::new(
                    NoticeSeverity::Warn,
                    "Cannot delete the active session.",
                ));
            } else {
                self.notice = None;
                self.confirm_delete = Some(id);
            }
        }
    }

    fn clamp_selection_and_preview_target(&mut self) -> Option<ResumePreviewTarget> {
        let (next_selected, selected_target) = {
            let rows = self.visible_rows();
            let next = if rows.is_empty() {
                0
            } else {
                self.selected.min(rows.len() - 1)
            };
            let target = rows.get(next).map(preview_target_for_row);
            (next, target)
        };
        self.selected = next_selected;
        selected_target
    }

    fn refresh_preview(&mut self, store: Option<&Arc<Mutex<SessionStore>>>) {
        let selected_target = self.selected_row().as_ref().map(preview_target_for_row);
        self.apply_preview_target(selected_target, store);
    }

    fn apply_preview_target(
        &mut self,
        selected_target: Option<ResumePreviewTarget>,
        store: Option<&Arc<Mutex<SessionStore>>>,
    ) {
        if self.preview_target == selected_target {
            return;
        }

        self.preview_target.clone_from(&selected_target);
        self.preview_entries.clear();
        self.preview_scroll.reset();

        let (Some(target), Some(store)) = (selected_target, store) else {
            return;
        };

        match target {
            ResumePreviewTarget::Session(id) => {
                let Ok(guard) = store.lock() else {
                    return;
                };
                let Ok((messages, has_compaction)) =
                    guard.load_recent_messages(&id, RESUME_PREVIEW_LIMIT)
                else {
                    return;
                };
                self.preview_entries = messages_to_transcript_entries(&messages, has_compaction);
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
                        messages_to_transcript_entries(&messages[..EPOCH_PREVIEW_LIMIT], false);
                    entries.push(TranscriptEntry::System(format!(
                        "Showing first {EPOCH_PREVIEW_LIMIT} of {} messages in this epoch.",
                        messages.len()
                    )));
                    self.preview_entries = entries;
                } else {
                    self.preview_entries = messages_to_transcript_entries(&messages, false);
                }
            }
        }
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
                _ = self.expanded_sessions.insert(parent_id.clone());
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
            _ = self.cached_epochs.insert(session_id.to_owned(), epochs);
        }
    }
}

struct TreeRowsCtx<'a> {
    tree: &'a [SessionTreeNode],
    children_by_tree: &'a [Vec<usize>],
    scoped_indices: &'a [usize],
    effectively_archived: &'a [bool],
}

struct SearchTreeCtx<'a, 'b> {
    sessions: &'a [SessionSummary],
    tree: &'b [SessionTreeNode],
    children_by_tree: &'b [Vec<usize>],
    scoped_indices: &'b [usize],
    effectively_archived: &'b [bool],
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
    let session_idx = ctx.scoped_indices[node.summary_index];
    let summary = &ctx.sessions[session_idx];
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
        is_archived: ctx.effectively_archived[session_idx],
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
    Select(usize, ResumePreviewTarget),
}

enum LeftAction {
    Collapse(String),
    Select(usize, ResumePreviewTarget),
}

fn preview_target_for_row(row: &ResumeRow<'_>) -> ResumePreviewTarget {
    match row {
        ResumeRow::Session { summary, .. } => ResumePreviewTarget::Session(summary.id.clone()),
        ResumeRow::Epoch { session, epoch, .. } => ResumePreviewTarget::Epoch {
            session_id: session.id.clone(),
            epoch_index: epoch.epoch_index,
        },
    }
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

pub(crate) fn with_session_store<T, E: std::fmt::Display>(
    store: &Mutex<SessionStore>,
    op: impl FnOnce(&SessionStore) -> Result<T, E>,
) -> Result<T, String> {
    let guard = store
        .lock()
        .map_err(|_| "session store lock poisoned".to_owned())?;
    op(&guard).map_err(|err| err.to_string())
}

impl App {
    pub fn open_resume_picker(&mut self, sessions: Vec<SessionSummary>) {
        if self.is_busy() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Cannot resume session while the agent is busy.",
            );
            return;
        }
        self.clear_overlay();
        self.last_click = None;
        self.active_session_mut().composer.clear_trigger();
        let meta = &self.sessions.active().meta;
        let cwd = meta.cwd.as_deref();
        let store = self.env.session_store.as_ref();
        let mut state = ResumeState::new(sessions, cwd);
        if let Some(active_id) = meta.session_id.as_deref() {
            state.expand_ancestors(active_id, store);
        }
        state.refresh_preview(store);
        self.resume = Some(state);
        self.clear_fullscreen_notice_for(NoticeSurface::Sessions);
        _ = self.open_and_focus_dock_pane(PaneKind::Sessions);
    }

    /// Merges live daemon sessions into an open `/resume` picker, adding ephemeral live sessions
    /// that are not yet persisted in SQLite and updating live state badges.
    pub fn merge_daemon_sessions(&mut self, live: Vec<ox_daemon::DaemonSessionInfo>) {
        if let Some(state) = self.resume.as_mut() {
            state.merge_live_sessions(live);
        }
    }

    #[must_use]
    pub fn is_resume_picker_open(&self) -> bool {
        self.resume.is_some() && self.dock.is_pane_active(PaneKind::Sessions)
    }

    #[must_use]
    pub fn is_resume_focused(&self) -> bool {
        self.resume.is_some() && self.is_dock_pane_focused(PaneKind::Sessions)
    }

    pub(crate) const fn has_resume_inline_prompt(&self) -> bool {
        match &self.resume {
            Some(state) => state.confirm_delete.is_some() || state.renaming.is_some(),
            None => false,
        }
    }

    pub fn close_resume_picker(&mut self) {
        let had_resume = self.resume.take().is_some();
        self.clear_fullscreen_notice_for(NoticeSurface::Sessions);
        self.last_click = None;
        self.close_dock_pane_and_refocus(PaneKind::Sessions);
        if had_resume {
            self.refresh_recent_sessions();
            if self.overlay.is_none() && self.permissions.active.is_none() {
                self.promote_next_permission();
            }
        }
    }

    pub fn toggle_sessions_pane(&mut self) {
        if self.is_resume_picker_open() {
            self.close_resume_picker();
            return;
        }
        if self.resume.is_some() {
            _ = self.open_and_focus_dock_pane(PaneKind::Sessions);
            return;
        }
        self.open_resume_from_store();
    }

    pub fn open_resume_from_store(&mut self) {
        if self.is_busy() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Cannot resume session while the agent is busy.",
            );
            return;
        }
        let sessions = match self.env.session_store.as_ref() {
            Some(store) => match with_session_store(store, |s| {
                s.list_session_summaries(SessionArchiveFilter::All)
            }) {
                Ok(sessions) => sessions,
                Err(err) => {
                    self.push_system_message(format!("failed to load sessions: {err}"));
                    return;
                }
            },
            None if self.daemon_mode => Vec::new(),
            None => {
                self.push_system_message(
                    "Session history is unavailable (no session store configured).",
                );
                return;
            }
        };
        self.open_resume_picker(sessions);
        if self.daemon_mode {
            self.pending_actions
                .push_back(AppAction::FetchDaemonSessions);
        }
    }

    pub(super) fn handle_resume_key(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
        if is_help_shortcut(key)
            && self.resume.as_ref().is_some_and(|s| {
                s.query.is_empty() && s.renaming.is_none() && s.confirm_delete.is_none()
            })
        {
            self.open_help_overlay(None);
            return None;
        }
        let state = self.resume.as_mut()?;
        let (outcome, typing) = state.handle_key(
            key,
            self.sessions.active().meta.session_id.as_deref(),
            self.env.session_store.as_ref(),
        );
        match typing {
            ResumeTyping::Typed => self.sessions.active_mut().activity.record_typing(now),
            ResumeTyping::Submitted => self.sessions.active_mut().activity.clear_typing(),
            ResumeTyping::None => {}
        }
        self.apply_resume_outcome(outcome)
    }

    pub(super) fn apply_resume_outcome(&mut self, outcome: ResumeOutcome) -> Option<AppAction> {
        match outcome {
            ResumeOutcome::Continue => None,
            ResumeOutcome::Close => {
                self.close_resume_picker();
                None
            }
            ResumeOutcome::Action(action) => {
                self.close_resume_picker();
                Some(action)
            }
        }
    }
}
