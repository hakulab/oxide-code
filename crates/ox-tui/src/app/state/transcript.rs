//! Transcript entries, expansion overrides, and visible-window tracking state.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::ops::Deref;

use ox_core::compaction::render_compaction_summary;
use ox_core::message::{ContentBlock, Message, Role};
use ox_protocol::tui::TranscriptViewMode;

use super::ScrollState;
use crate::app::events::{
    compaction_summary_entry, is_rewindable_user_turn, messages_to_transcript_entries,
};
use crate::app::{DEFAULT_CLEAR_KEEP_TURNS, TranscriptEntry};
use crate::render::markdown::MarkdownCache;
use crate::render::transcript_cache::TranscriptRenderCache;

/// Per-entry expand overrides and Focus group overrides keyed by absolute transcript entry index.
#[derive(Debug, Clone, Default)]
pub struct ExpandOverrides {
    entries: HashSet<usize>,
    expanded_groups: HashSet<usize>,
    revision: u64,
}

impl PartialEq for ExpandOverrides {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries && self.expanded_groups == other.expanded_groups
    }
}

impl Eq for ExpandOverrides {}

impl ExpandOverrides {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.expanded_groups.is_empty()
    }

    #[must_use]
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) const fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    #[must_use]
    pub fn is_expanded(&self, default_expanded: bool, entry_idx: usize) -> bool {
        default_expanded ^ self.entries.contains(&entry_idx)
    }

    #[must_use]
    pub fn is_group_expanded(&self, anchor: usize) -> bool {
        self.expanded_groups.contains(&anchor)
    }

    pub fn toggle(&mut self, entry_idx: usize) {
        if !self.entries.remove(&entry_idx) {
            _ = self.entries.insert(entry_idx);
        }
        self.bump_revision();
    }

    pub fn toggle_group(&mut self, anchor: usize) {
        if !self.expanded_groups.remove(&anchor) {
            _ = self.expanded_groups.insert(anchor);
        }
        self.bump_revision();
    }

    pub fn clear(&mut self) {
        if !self.entries.is_empty() || !self.expanded_groups.is_empty() {
            self.entries.clear();
            self.expanded_groups.clear();
            self.bump_revision();
        }
    }

    pub fn truncate(&mut self, len: usize) {
        let before_entries = self.entries.len();
        let before_groups = self.expanded_groups.len();
        self.entries.retain(|&idx| idx < len);
        self.expanded_groups.retain(|&idx| idx < len);
        if self.entries.len() != before_entries || self.expanded_groups.len() != before_groups {
            self.bump_revision();
        }
    }

    pub fn prune_before(&mut self, min_idx: usize) {
        let before_entries = self.entries.len();
        let before_groups = self.expanded_groups.len();
        self.entries.retain(|&idx| idx >= min_idx);
        self.expanded_groups.retain(|&idx| idx >= min_idx);
        if self.entries.len() != before_entries || self.expanded_groups.len() != before_groups {
            self.bump_revision();
        }
    }

    pub fn remove_at(&mut self, pos: usize) {
        let changed = !self.entries.is_empty() || !self.expanded_groups.is_empty();
        if !changed {
            return;
        }
        self.entries = shift_indices_after_remove(&mut self.entries, pos);
        self.expanded_groups = shift_indices_after_remove(&mut self.expanded_groups, pos);
        self.bump_revision();
    }
}

fn shift_indices_after_remove(set: &mut HashSet<usize>, pos: usize) -> HashSet<usize> {
    set.drain()
        .filter_map(|idx| match idx.cmp(&pos) {
            Ordering::Less => Some(idx),
            Ordering::Equal => None,
            Ordering::Greater => Some(idx - 1),
        })
        .collect()
}

/// Transcript entry list paired with per-entry and collection revision counters so mutations
/// cannot drift from render-cache invalidation.
#[derive(Debug, Clone)]
pub struct TrackedEntries {
    entries: Vec<TranscriptEntry>,
    revs: Vec<u64>,
    next_rev: u64,
    collection_rev: u64,
}

impl Default for TrackedEntries {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for TrackedEntries {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Eq for TrackedEntries {}

impl PartialEq<Vec<TranscriptEntry>> for TrackedEntries {
    fn eq(&self, other: &Vec<TranscriptEntry>) -> bool {
        self.entries == *other
    }
}

impl PartialEq<[TranscriptEntry]> for TrackedEntries {
    fn eq(&self, other: &[TranscriptEntry]) -> bool {
        self.entries.as_slice() == other
    }
}

impl Deref for TrackedEntries {
    type Target = [TranscriptEntry];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl TrackedEntries {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            revs: Vec::new(),
            next_rev: 1,
            collection_rev: 1,
        }
    }

    #[must_use]
    pub fn from_vec(entries: Vec<TranscriptEntry>) -> Self {
        let mut tracked = Self::new();
        tracked.replace_all(entries);
        tracked
    }

    #[must_use]
    pub fn as_slice(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    pub(crate) const fn collection_rev(&self) -> u64 {
        self.collection_rev
    }

    pub(crate) fn revs_from(&self, offset: usize) -> &[u64] {
        &self.revs[offset.min(self.revs.len())..]
    }

    pub(crate) fn push(&mut self, entry: TranscriptEntry) {
        let rev = self.alloc_rev();
        self.entries.push(entry);
        self.revs.push(rev);
        self.bump_collection();
    }

    pub(crate) fn remove(&mut self, idx: usize) -> TranscriptEntry {
        let removed = self.entries.remove(idx);
        _ = self.revs.remove(idx);
        self.bump_collection();
        removed
    }

    pub(crate) fn drain_prefix(&mut self, count: usize) {
        let n = count.min(self.entries.len());
        if n > 0 {
            self.entries.drain(..n);
            self.revs.drain(..n);
            self.bump_collection();
        }
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        if len < self.entries.len() {
            self.entries.truncate(len);
            self.revs.truncate(len);
            self.bump_collection();
        }
    }

    pub(crate) fn clear(&mut self) {
        if !self.entries.is_empty() {
            self.entries.clear();
            self.revs.clear();
            self.bump_collection();
        }
    }

    pub(crate) fn replace_all(&mut self, entries: Vec<TranscriptEntry>) {
        self.entries = entries;
        self.revs.clear();
        self.revs.reserve(self.entries.len());
        for _ in 0..self.entries.len() {
            let rev = self.alloc_rev();
            self.revs.push(rev);
        }
        self.bump_collection();
    }

    pub(crate) fn mutate_at<R>(
        &mut self,
        idx: usize,
        f: impl FnOnce(&mut TranscriptEntry) -> R,
    ) -> Option<R> {
        let entry = self.entries.get_mut(idx)?;
        let result = f(entry);
        let rev = self.alloc_rev();
        self.revs[idx] = rev;
        self.bump_collection();
        Some(result)
    }

    pub(crate) fn mutate_last_if(&mut self, f: impl FnOnce(&mut TranscriptEntry) -> bool) -> bool {
        let Some(last) = self.entries.last_mut() else {
            return false;
        };
        if !f(last) {
            return false;
        }
        let rev = self.alloc_rev();
        let last_idx = self.revs.len() - 1;
        self.revs[last_idx] = rev;
        self.bump_collection();
        true
    }

    pub(crate) fn mutate_rev_find(
        &mut self,
        predicate: impl Fn(&TranscriptEntry) -> bool,
        f: impl FnOnce(&mut TranscriptEntry),
    ) -> bool {
        let Some((idx, entry)) = self
            .entries
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, entry)| predicate(entry))
        else {
            return false;
        };
        f(entry);
        let rev = self.alloc_rev();
        self.revs[idx] = rev;
        self.bump_collection();
        true
    }

    pub(crate) fn mutate_each_if(&mut self, mut f: impl FnMut(&mut TranscriptEntry) -> bool) {
        let mut any_dirty = false;
        for idx in 0..self.entries.len() {
            if f(&mut self.entries[idx]) {
                self.revs[idx] = self.alloc_rev();
                any_dirty = true;
            }
        }
        if any_dirty {
            self.bump_collection();
        }
    }

    const fn alloc_rev(&mut self) -> u64 {
        let rev = self.next_rev;
        self.next_rev = self.next_rev.wrapping_add(1);
        if self.next_rev == 0 {
            self.next_rev = 1;
        }
        rev
    }

    const fn bump_collection(&mut self) {
        self.collection_rev = self.collection_rev.wrapping_add(1);
        if self.collection_rev == 0 {
            self.collection_rev = 1;
        }
    }
}

/// Active transcript view mode with per-entry and Focus group overrides by absolute entry index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpandState {
    view: TranscriptViewMode,
    overrides: ExpandOverrides,
}

impl ExpandState {
    #[must_use]
    pub fn new(default_expanded: bool) -> Self {
        Self {
            view: if default_expanded {
                TranscriptViewMode::Expanded
            } else {
                TranscriptViewMode::Normal
            },
            overrides: ExpandOverrides::new(),
        }
    }

    #[must_use]
    pub const fn view(&self) -> TranscriptViewMode {
        self.view
    }

    #[must_use]
    pub const fn default_expanded(&self) -> bool {
        matches!(self.view, TranscriptViewMode::Expanded)
    }

    #[must_use]
    pub const fn overrides(&self) -> &ExpandOverrides {
        &self.overrides
    }

    pub fn set_view(&mut self, view: TranscriptViewMode) {
        self.view = view;
        self.overrides.clear();
        self.overrides.bump_revision();
    }

    pub fn toggle_all(&mut self) {
        let next = if self.view == TranscriptViewMode::Expanded {
            TranscriptViewMode::Normal
        } else {
            TranscriptViewMode::Expanded
        };
        self.set_view(next);
    }

    pub fn toggle_focus(&mut self) {
        let next = if self.view == TranscriptViewMode::Focus {
            TranscriptViewMode::Normal
        } else {
            TranscriptViewMode::Focus
        };
        self.set_view(next);
    }

    pub fn toggle_group(&mut self, anchor: usize) {
        self.overrides.toggle_group(anchor);
    }

    pub fn set_default(&mut self, expanded: bool) {
        self.set_view(if expanded {
            TranscriptViewMode::Expanded
        } else {
            TranscriptViewMode::Normal
        });
    }

    #[must_use]
    pub fn is_expanded(&self, entry_idx: usize) -> bool {
        self.overrides
            .is_expanded(self.default_expanded(), entry_idx)
    }

    pub fn toggle_entry(&mut self, entry_idx: usize) {
        self.overrides.toggle(entry_idx);
    }

    pub fn clear_overrides(&mut self) {
        self.overrides.clear();
    }

    pub fn truncate(&mut self, len: usize) {
        self.overrides.truncate(len);
    }

    pub fn prune_before(&mut self, min_idx: usize) {
        self.overrides.prune_before(min_idx);
    }

    pub fn remove_at(&mut self, pos: usize) {
        self.overrides.remove_at(pos);
    }
}

#[derive(Debug)]
pub(in crate::app) struct TranscriptState {
    pub(in crate::app) entries: TrackedEntries,
    pub(in crate::app) pending_citations: Vec<serde_json::Value>,
    visible_start: usize,
    hidden_turns: usize,
    pub(in crate::app) clear_keep_turns: usize,
    pub(in crate::app) messages: Vec<Message>,
    pub(in crate::app) has_leading_compaction_summary: bool,
    pub(in crate::app) scroll: ScrollState,
    pub(in crate::app) expand: ExpandState,
    pub(in crate::app) markdown_caches: RefCell<Vec<MarkdownCache>>,
    pub(in crate::app) render_cache: RefCell<TranscriptRenderCache>,
}

impl Default for TranscriptState {
    fn default() -> Self {
        Self {
            entries: TrackedEntries::new(),
            pending_citations: Vec::new(),
            visible_start: 0,
            hidden_turns: 0,
            clear_keep_turns: DEFAULT_CLEAR_KEEP_TURNS,
            messages: Vec::new(),
            has_leading_compaction_summary: false,
            scroll: ScrollState::new(),
            expand: ExpandState::default(),
            markdown_caches: RefCell::new(Vec::new()),
            render_cache: RefCell::new(TranscriptRenderCache::new()),
        }
    }
}

impl TranscriptState {
    pub(in crate::app) fn visible_start(&self) -> usize {
        self.visible_start.min(self.entries.len())
    }

    pub(in crate::app) fn visible_entries(&self) -> &[TranscriptEntry] {
        &self.entries[self.visible_start()..]
    }

    pub(in crate::app) const fn hidden_turns(&self) -> usize {
        self.hidden_turns
    }

    pub(in crate::app) fn attachment_count(&self) -> usize {
        self.attachment_count_before(self.entries.len())
    }

    pub(in crate::app) fn attachment_count_before(&self, end_idx: usize) -> usize {
        self.entries[..end_idx.min(self.entries.len())]
            .iter()
            .map(|entry| match entry {
                TranscriptEntry::User(msg) => msg.attachment_count(),
                _ => 0,
            })
            .sum()
    }

    pub(in crate::app) fn page_scroll_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }

    pub(in crate::app) fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    pub(in crate::app) fn discard_last_user_prompt(&mut self) {
        let Some(entry_pos) = self.entries.iter().rposition(|entry| {
            matches!(
                entry,
                TranscriptEntry::User(_) | TranscriptEntry::BackgroundNotification { .. }
            )
        }) else {
            return;
        };
        let trailing_injected_shells = self.entries[entry_pos + 1..]
            .iter()
            .filter(|entry| matches!(entry, TranscriptEntry::Shell { injected: true, .. }))
            .count();
        let Some(msg_pos) = self
            .messages
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, msg)| msg.role == Role::User)
            .nth(trailing_injected_shells)
            .map(|(idx, _)| idx)
        else {
            return;
        };
        self.messages.remove(msg_pos);
        _ = self.entries.remove(entry_pos);
        self.expand.remove_at(entry_pos);
        if entry_pos < self.visible_start {
            self.visible_start -= 1;
            self.hidden_turns = self.hidden_turns.saturating_sub(1);
        } else {
            let cache_idx = entry_pos - self.visible_start;
            let mut caches = self.markdown_caches.borrow_mut();
            if cache_idx < caches.len() {
                caches.remove(cache_idx);
            }
        }
    }

    pub(in crate::app) fn replace_transcript_from_messages_with_compaction(
        &mut self,
        messages: Vec<Message>,
        has_leading_compaction_summary: bool,
    ) {
        let has_leading_compaction_summary = has_leading_compaction_summary && !messages.is_empty();
        let entries = messages_to_transcript_entries(&messages, has_leading_compaction_summary);
        self.replace_entries_and_messages(entries, messages, has_leading_compaction_summary, true);
    }

    pub(in crate::app) fn replace_entries_and_messages(
        &mut self,
        entries: Vec<TranscriptEntry>,
        messages: Vec<Message>,
        has_leading_compaction_summary: bool,
        reset_scroll: bool,
    ) {
        let has_leading_compaction_summary = has_leading_compaction_summary && !messages.is_empty();
        self.entries.replace_all(entries);
        self.pending_citations.clear();
        self.visible_start = 0;
        self.hidden_turns = 0;
        if reset_scroll {
            self.scroll.reset();
        }
        self.expand.clear_overrides();
        self.markdown_caches.borrow_mut().clear();
        self.messages = messages;
        self.has_leading_compaction_summary = has_leading_compaction_summary;
    }

    pub(in crate::app) fn refresh_leading_compaction_summary(
        &mut self,
        parent_id: &str,
        new_id: &str,
    ) {
        if !self.has_leading_compaction_summary {
            return;
        }
        let Some(first) = self.messages.first_mut() else {
            return;
        };
        let Some(meta) = first.compaction.as_deref_mut() else {
            return;
        };
        if meta.archived_session_id.as_deref() != Some(parent_id) {
            return;
        }
        meta.archived_session_id = Some(new_id.to_owned());
        let rendered = render_compaction_summary(meta);
        first.content = vec![ContentBlock::Text {
            text: rendered,
            citations: Vec::new(),
        }];
        let replacement = compaction_summary_entry(first);
        let updated = self
            .entries
            .mutate_at(0, |entry| {
                if matches!(entry, TranscriptEntry::CompactionSummary { .. }) {
                    *entry = replacement.clone();
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if updated {
            self.markdown_caches.borrow_mut().clear();
        }
    }

    pub(in crate::app) fn push_system_message(&mut self, msg: impl Into<String>) {
        self.entries.push(TranscriptEntry::System(msg.into()));
        self.scroll.reset();
    }

    pub(in crate::app) fn push_recap_card(&mut self, content: impl Into<String>) {
        self.entries.push(TranscriptEntry::Recap {
            content: content.into(),
        });
        self.scroll.reset();
    }

    pub(in crate::app) fn record_shell_result_with_body(
        &mut self,
        command: String,
        output: String,
        exit_code: Option<i32>,
        injected_body: Option<String>,
    ) {
        let injected = injected_body.is_some();
        if let Some(body) = injected_body {
            self.messages.push(Message::user(body));
        }
        self.entries.push(TranscriptEntry::Shell {
            command,
            output,
            exit_code,
            injected,
        });
        self.scroll.reset();
    }

    pub(in crate::app) fn clear_screen(&mut self, keep_turns: Option<usize>) {
        let keep = keep_turns.unwrap_or(self.clear_keep_turns);
        let turn_starts: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| entry.is_user_turn_entry().then_some(idx))
            .collect();
        let total_turns = turn_starts.len();

        if keep == 0 {
            self.visible_start = self.entries.len();
            self.hidden_turns = total_turns;
        } else if total_turns > keep {
            let hidden = total_turns - keep;
            self.visible_start = turn_starts[hidden];
            self.hidden_turns = hidden;
        } else {
            self.visible_start = 0;
            self.hidden_turns = 0;
        }

        self.scroll.reset();
    }

    pub(in crate::app) fn clear(&mut self) {
        self.entries.clear();
        self.visible_start = 0;
        self.hidden_turns = 0;
        self.messages.clear();
        self.has_leading_compaction_summary = false;
        self.scroll.reset();
        self.expand.clear_overrides();
        self.markdown_caches.borrow_mut().clear();
    }

    pub(in crate::app) fn rewind_before_turn(&mut self, turn_index: usize) -> Option<Message> {
        let has_summary = self.has_leading_compaction_summary;
        let (msg_idx, msg) = self
            .messages
            .iter()
            .enumerate()
            .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
            .nth(turn_index)?;
        let removed = msg.clone();

        let entry_idx = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.is_user_turn_entry())
            .nth(turn_index)
            .map(|(idx, _)| idx);

        if let Some(idx) = entry_idx {
            let old_visible_start = self.visible_start;
            self.messages.truncate(msg_idx);
            self.entries.truncate(idx);
            self.expand.truncate(idx);
            self.visible_start = self.visible_start.min(self.entries.len());
            self.hidden_turns = self
                .entries
                .iter()
                .take(self.visible_start)
                .filter(|entry| entry.is_user_turn_entry())
                .count();
            self.markdown_caches
                .borrow_mut()
                .truncate(idx.saturating_sub(old_visible_start));
            self.scroll.reset();
        } else {
            self.messages.truncate(msg_idx);
            let remaining = std::mem::take(&mut self.messages);
            self.replace_transcript_from_messages_with_compaction(remaining, has_summary);
        }

        Some(removed)
    }
}

pub(crate) fn format_injected_shell_body(
    command: &str,
    output: &str,
    exit_code: Option<i32>,
) -> String {
    let status = exit_code.map_or_else(|| "error".to_owned(), |code| code.to_string());
    if output.is_empty() {
        format!("$ {command}\n(exit {status})")
    } else {
        format!("$ {command}\n(exit {status})\n{output}")
    }
}
