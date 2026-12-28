//! Sub-state and scroll / tracking primitives backing [`super::App`].

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{SteeringMessage, SteeringOrigin, SteeringSender};
use ox_core::catalog::ModelPricing;
use ox_core::client::{ReasoningEffort, Usage};
use ox_core::compaction::render_compaction_summary;
use ox_core::config::AttachmentsConfig;
use ox_core::context::AgentContextMetadata;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    PluginClient, PluginHint, PluginLifecycleEvent, PluginNoticeEvent, PluginTaskEvent,
};
use ox_core::session::{SessionRecord, SessionStore};
use ox_core::skills::SkillRegistry;
use ox_core::sqlite::now_millis;
use ox_protocol::tui::TranscriptViewMode;
use tokio::sync::mpsc;

use super::events::{
    compaction_summary_entry, is_rewindable_user_turn, messages_to_transcript_entries,
};
use super::theme_picker::TuiOverrideLayers;
use super::types::{SpacedBlock, for_each_spaced_block};
use super::{
    AppStatus, DEFAULT_CLEAR_KEEP_TURNS, PluginLoadKind, PluginRestartStatus, TranscriptEntry,
};
use crate::hints::HintStore;
use crate::input::history::{HistoryStore, PromptHistory};
use crate::input::text_input::TextInput;
use crate::input::tokens::{
    AttachmentStore, InlineTokenSpan, ResolvedSubmission, find_inline_token_spans,
    resolve_composer_blocks, span_containing, span_for_backspace, span_for_delete,
};
use crate::input::trigger::ActiveTrigger;
use crate::permissions::{PendingPermissionRequest, PermissionRequestReceiver};
use crate::render::markdown::MarkdownCache;
use crate::render::statusline::{RenderedStatusline, StatusLineConfig};
use crate::render::transcript_cache::TranscriptRenderCache;
use crate::runner::PluginReloader;
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::Theme;

pub(crate) const DEFAULT_PAGE_SCROLL_STEP: u16 = 5;
const DEFAULT_TOP_PAGE_SCROLL_STEP: u16 = 10;

/// Bottom-anchored vertical scroll state (`0` = bottom) with interior mutability for render-time
/// clamping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrollState {
    scroll: Cell<u16>,
    viewport_height: Cell<u16>,
    last_max_scroll: Cell<Option<u16>>,
    unread_entries: Cell<usize>,
    has_unread_stream: Cell<bool>,
}

impl ScrollState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            scroll: Cell::new(0),
            viewport_height: Cell::new(0),
            last_max_scroll: Cell::new(None),
            unread_entries: Cell::new(0),
            has_unread_stream: Cell::new(false),
        }
    }

    #[must_use]
    pub fn offset(&self) -> u16 {
        self.scroll.get()
    }

    #[must_use]
    pub fn is_scrolled_up(&self) -> bool {
        self.scroll.get() > 0
    }

    pub fn set_offset(&self, offset: u16) {
        self.scroll.set(offset);
        if offset == 0 {
            self.clear_unread();
        }
    }

    pub fn scroll_to_bottom(&self) {
        self.set_offset(0);
    }

    #[must_use]
    pub fn unread_entries(&self) -> usize {
        self.unread_entries.get()
    }

    #[must_use]
    pub fn has_unread_stream(&self) -> bool {
        self.has_unread_stream.get()
    }

    #[must_use]
    pub fn has_unread(&self) -> bool {
        self.unread_entries.get() > 0 || self.has_unread_stream.get()
    }

    pub fn clear_unread(&self) {
        self.unread_entries.set(0);
        self.has_unread_stream.set(false);
    }

    pub fn record_unread_delta(
        &self,
        prev_len: usize,
        new_len: usize,
        prev_rev: u64,
        new_rev: u64,
    ) {
        if !self.is_scrolled_up() {
            return;
        }
        if new_len > prev_len {
            self.unread_entries
                .set(self.unread_entries.get().saturating_add(new_len - prev_len));
        } else if new_rev != prev_rev {
            self.has_unread_stream.set(true);
        }
    }

    /// Last rendered viewport inner height in lines, or `0` before the first frame.
    #[must_use]
    pub fn viewport_height(&self) -> u16 {
        self.viewport_height.get()
    }

    pub fn set_viewport_height(&self, height: u16) {
        self.viewport_height.set(height);
    }

    pub fn scroll_by(&self, lines: u16, up: bool) {
        let current = self.scroll.get();
        let next = if up {
            current.saturating_add(lines)
        } else {
            current.saturating_sub(lines)
        };
        self.set_offset(next);
    }

    pub fn clamp(&self, max_scroll: u16) -> u16 {
        let clamped = self.scroll.get().min(max_scroll);
        self.set_offset(clamped);
        clamped
    }

    /// Clamps scroll against `max_scroll`, freezing the visible viewport top while
    /// `pause_auto_follow` is active so streaming tokens do not shift text under a drag selection.
    pub fn resolve_offset(&self, max_scroll: u16, pause_auto_follow: bool) -> u16 {
        if pause_auto_follow
            && let Some(prev_max) = self.last_max_scroll.get()
            && max_scroll > prev_max
        {
            let delta = max_scroll - prev_max;
            self.scroll.set(self.scroll.get().saturating_add(delta));
        }
        self.last_max_scroll.set(Some(max_scroll));
        self.clamp(max_scroll)
    }

    pub fn reset(&self) {
        self.set_offset(0);
        self.last_max_scroll.set(None);
    }

    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        let height = self.viewport_height.get();
        if height == 0 {
            DEFAULT_PAGE_SCROLL_STEP
        } else {
            height.saturating_sub(2).max(1)
        }
    }
}

/// Top-anchored vertical scroll state (`0` = top) with interior mutability for render-time
/// viewport tracking and clamping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopScrollState {
    offset: Cell<u16>,
    max_scroll: Cell<u16>,
    viewport_height: Cell<u16>,
}

impl TopScrollState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            offset: Cell::new(0),
            max_scroll: Cell::new(0),
            viewport_height: Cell::new(0),
        }
    }

    #[must_use]
    pub fn offset(&self) -> u16 {
        self.offset.get()
    }

    #[must_use]
    pub fn max_scroll(&self) -> u16 {
        self.max_scroll.get()
    }

    #[must_use]
    pub fn is_scrollable(&self) -> bool {
        self.max_scroll.get() > 0
    }

    pub fn set_offset(&self, offset: u16) {
        self.offset.set(offset);
    }

    /// Last rendered viewport inner height in lines, or `0` before the first frame.
    #[must_use]
    pub fn viewport_height(&self) -> u16 {
        self.viewport_height.get()
    }

    pub fn scroll_by(&self, lines: u16, up: bool) {
        let has_layout = self.viewport_height.get() > 0;
        let max_scroll = self.max_scroll.get();
        let current = if has_layout {
            self.offset.get().min(max_scroll)
        } else {
            self.offset.get()
        };
        let next = if up {
            current.saturating_sub(lines)
        } else {
            let next = current.saturating_add(lines);
            if has_layout {
                next.min(max_scroll)
            } else {
                next
            }
        };
        self.offset.set(next);
    }

    pub fn scroll_to_top(&self) {
        self.offset.set(0);
    }

    pub fn scroll_to_bottom(&self) {
        let target = if self.viewport_height.get() > 0 {
            self.max_scroll.get()
        } else {
            u16::MAX
        };
        self.offset.set(target);
    }

    pub fn clamp(&self, max_scroll: u16) -> u16 {
        self.max_scroll.set(max_scroll);
        let clamped = self.offset.get().min(max_scroll);
        self.offset.set(clamped);
        clamped
    }

    /// Records the rendered viewport height and maximum scroll offset, clamping and returning the
    /// effective offset.
    pub fn record_viewport(&self, viewport_height: u16, max_scroll: u16) -> u16 {
        self.viewport_height.set(viewport_height);
        self.clamp(max_scroll)
    }

    pub fn reset(&self) {
        self.offset.set(0);
        self.max_scroll.set(0);
        self.viewport_height.set(0);
    }

    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        let height = self.viewport_height.get();
        if height == 0 {
            DEFAULT_TOP_PAGE_SCROLL_STEP
        } else {
            height.saturating_sub(2).max(1)
        }
    }

    /// Handles arrow, paging, home / end, and Vim scroll keys, returning `true` when consumed.
    pub fn handle_scroll_key(&self, key: KeyEvent) -> bool {
        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.scroll_by(1, true);
                true
            }
            (KeyCode::Down, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.scroll_by(1, false);
                true
            }
            (KeyCode::PageUp, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.scroll_by(self.page_scroll_step(), true);
                true
            }
            (KeyCode::PageDown, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.scroll_by(self.page_scroll_step(), false);
                true
            }
            (KeyCode::Home, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('g'), KeyModifiers::NONE) => {
                self.scroll_to_top();
                true
            }
            (KeyCode::End | KeyCode::Char('G'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.scroll_to_bottom();
                true
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ModeSelection {
    Default,
    PendingAuto,
    Selected,
}

#[derive(Debug)]
pub(super) struct AppEnvironment {
    pub(super) workspace_trusted: Option<bool>,
    pub(super) sandbox_enabled: bool,
    pub(super) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(super) hint_store: Option<HintStore>,
    pub(super) history_store: Option<HistoryStore>,
    pub(super) plugins: Vec<Arc<PluginClient>>,
    pub(super) skills: Option<Arc<SkillRegistry>>,
    pub(super) recent_sessions: Vec<SessionRecord>,
    pub(super) app_version: Cow<'static, str>,
    pub(super) plugin_count_override: Option<usize>,
    task_clock_override: Option<Instant>,
    wall_clock_ms_override: Option<i64>,
}

impl Default for AppEnvironment {
    fn default() -> Self {
        Self {
            workspace_trusted: None,
            sandbox_enabled: false,
            session_store: None,
            hint_store: None,
            history_store: None,
            plugins: Vec::new(),
            skills: None,
            recent_sessions: Vec::new(),
            app_version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
            plugin_count_override: None,
            task_clock_override: None,
            wall_clock_ms_override: None,
        }
    }
}

impl AppEnvironment {
    pub(super) fn task_clock_now(&self) -> Instant {
        self.task_clock_override.unwrap_or_else(Instant::now)
    }

    pub(super) const fn set_task_clock_override(&mut self, now: Option<Instant>) {
        self.task_clock_override = now;
    }

    pub(super) fn wall_clock_now_ms(&self) -> i64 {
        self.wall_clock_ms_override.unwrap_or_else(now_millis)
    }

    pub(super) const fn set_wall_clock_ms_override(&mut self, now_ms: Option<i64>) {
        self.wall_clock_ms_override = now_ms;
    }
}

#[derive(Debug)]
pub(super) struct SessionMeta {
    pub(super) model: String,
    pub(super) active_model_key: Option<String>,
    pub(super) model_display_name: Option<String>,
    pub(super) provider: Option<String>,
    pub(super) reasoning_effort: Option<ReasoningEffort>,
    pub(super) session_id: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) session_mode: SessionMode,
    pub(super) has_permission_classifier: bool,
    pub(super) mode_selection: ModeSelection,
}

impl SessionMeta {
    pub(super) fn new(model: String) -> Self {
        Self {
            model,
            active_model_key: None,
            model_display_name: None,
            provider: None,
            reasoning_effort: None,
            session_id: None,
            cwd: None,
            session_mode: SessionMode::default(),
            has_permission_classifier: false,
            mode_selection: ModeSelection::Default,
        }
    }
}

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

/// Active transcript view mode with per-entry and Focus group overrides keyed by absolute entry
/// index.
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
pub(super) struct TranscriptState {
    pub(super) entries: TrackedEntries,
    visible_start: usize,
    hidden_turns: usize,
    pub(super) clear_keep_turns: usize,
    pub(super) messages: Vec<Message>,
    pub(super) has_leading_compaction_summary: bool,
    pub(super) scroll: ScrollState,
    pub(super) expand: ExpandState,
    pub(super) markdown_caches: RefCell<Vec<MarkdownCache>>,
    pub(super) render_cache: RefCell<TranscriptRenderCache>,
}

impl Default for TranscriptState {
    fn default() -> Self {
        Self {
            entries: TrackedEntries::new(),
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
    pub(super) fn visible_start(&self) -> usize {
        self.visible_start.min(self.entries.len())
    }

    pub(super) fn visible_entries(&self) -> &[TranscriptEntry] {
        &self.entries[self.visible_start()..]
    }

    pub(super) const fn hidden_turns(&self) -> usize {
        self.hidden_turns
    }

    pub(super) fn page_scroll_step(&self) -> u16 {
        self.scroll.page_scroll_step()
    }

    pub(super) fn scroll_by(&self, lines: u16, up: bool) {
        self.scroll.scroll_by(lines, up);
    }

    pub(super) fn discard_last_user_prompt(&mut self) {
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

    pub(super) fn replace_transcript_from_messages_with_compaction(
        &mut self,
        messages: Vec<Message>,
        has_leading_compaction_summary: bool,
    ) {
        let has_leading_compaction_summary = has_leading_compaction_summary && !messages.is_empty();
        let entries = messages_to_transcript_entries(&messages, has_leading_compaction_summary);
        self.replace_entries_and_messages(entries, messages, has_leading_compaction_summary, true);
    }

    pub(super) fn replace_entries_and_messages(
        &mut self,
        entries: Vec<TranscriptEntry>,
        messages: Vec<Message>,
        has_leading_compaction_summary: bool,
        reset_scroll: bool,
    ) {
        let has_leading_compaction_summary = has_leading_compaction_summary && !messages.is_empty();
        self.entries.replace_all(entries);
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

    pub(super) fn refresh_leading_compaction_summary(&mut self, parent_id: &str, new_id: &str) {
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
        first.content = vec![ContentBlock::Text { text: rendered }];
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

    pub(super) fn push_system_message(&mut self, msg: impl Into<String>) {
        self.entries.push(TranscriptEntry::System(msg.into()));
        self.scroll.reset();
    }

    pub(super) fn push_recap_card(&mut self, content: impl Into<String>) {
        self.entries.push(TranscriptEntry::Recap {
            content: content.into(),
        });
        self.scroll.reset();
    }

    pub(super) fn record_shell_result_with_body(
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

    pub(super) fn clear_screen(&mut self, keep_turns: Option<usize>) {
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

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.visible_start = 0;
        self.hidden_turns = 0;
        self.messages.clear();
        self.has_leading_compaction_summary = false;
        self.scroll.reset();
        self.expand.clear_overrides();
        self.markdown_caches.borrow_mut().clear();
    }

    pub(super) fn rewind_before_turn(&mut self, turn_index: usize) -> Option<Message> {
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

#[derive(Debug)]
pub(super) struct ComposerState {
    pub(super) input: TextInput,
    pub(super) attachment_store: AttachmentStore,
    pub(super) attachment_max_bytes: usize,
    pub(super) history: PromptHistory,
    pub(super) active_trigger: Option<ActiveTrigger>,
    pub(super) cached_trigger_files: Option<Vec<String>>,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self {
            input: TextInput::default(),
            attachment_store: AttachmentStore::default(),
            attachment_max_bytes: AttachmentsConfig::default().max_bytes,
            history: PromptHistory::default(),
            active_trigger: None,
            cached_trigger_files: None,
        }
    }
}

impl ComposerState {
    pub(super) const fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    fn prune_unreferenced_tokens(&mut self) {
        let input = &self.input;
        let history_draft = self.history.draft();
        let is_referenced = |placeholder: &str| {
            input.references_substring(placeholder)
                || history_draft.is_some_and(|draft| draft.contains(placeholder))
        };
        self.attachment_store.retain_referenced(is_referenced);
    }

    pub(super) fn inline_token_spans(&self) -> Vec<InlineTokenSpan> {
        find_inline_token_spans(self.input.as_str(), &self.attachment_store)
    }

    pub(super) fn clear_all(&mut self) {
        self.input.clear();
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        self.clear_trigger();
    }

    pub(super) fn clear_trigger(&mut self) {
        self.active_trigger = None;
        self.cached_trigger_files = None;
    }

    pub(super) fn set_input(&mut self, text: String) {
        self.input.set_text(text);
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        self.clear_trigger();
    }

    pub(super) fn has_non_text_attachments(&self) -> bool {
        resolve_composer_blocks(self.input.as_str(), &self.attachment_store)
            .content
            .iter()
            .any(|block| !matches!(block, ContentBlock::Text { .. }))
    }

    pub(super) fn take_submission(&mut self) -> ResolvedSubmission {
        let raw = self.input.take_text();
        let resolved = resolve_composer_blocks(&raw, &self.attachment_store);
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        resolved
    }

    pub(super) fn take_input(&mut self) -> String {
        let raw = self.input.take_text();
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        raw
    }

    pub(super) fn insert_pasted_text(
        &mut self,
        text: &str,
        glyphs: &TuiGlyphsConfig,
    ) -> Result<(), ox_core::attachments::AttachmentLoadError> {
        let placeholder =
            self.attachment_store
                .insert_pasted_text(text, self.attachment_max_bytes, glyphs)?;
        self.snap_cursor_past_interior_token();
        self.input.insert_str(&placeholder);
        self.reset_history_browsing();
        Ok(())
    }

    pub(super) fn insert_attachments(
        &mut self,
        blocks: impl IntoIterator<Item = ContentBlock>,
        glyphs: &TuiGlyphsConfig,
    ) {
        let placeholders: Vec<String> = blocks
            .into_iter()
            .map(|block| self.attachment_store.insert(block, glyphs))
            .collect();
        if placeholders.is_empty() {
            return;
        }
        self.snap_cursor_past_interior_token();
        let joined = placeholders.join(" ");
        self.input.insert_str(&joined);
        self.reset_history_browsing();
    }

    pub(super) fn load_blocks(&mut self, blocks: Vec<ContentBlock>, glyphs: &TuiGlyphsConfig) {
        self.input.set_text(String::new());
        self.reset_history_browsing();
        self.prune_unreferenced_tokens();
        let rendered = self.render_blocks_to_inline_text(blocks, glyphs);
        self.set_input(rendered);
    }

    pub(super) fn prepend_blocks(&mut self, blocks: Vec<ContentBlock>, glyphs: &TuiGlyphsConfig) {
        let prefix = self.render_blocks_to_inline_text(blocks, glyphs);
        if prefix.is_empty() {
            return;
        }
        if self.input.is_empty() {
            self.set_input(prefix);
        } else {
            let existing = self.input.as_str();
            let combined = format!("{prefix}\n{existing}");
            self.set_input(combined);
        }
    }

    fn render_blocks_to_inline_text(
        &mut self,
        blocks: Vec<ContentBlock>,
        glyphs: &TuiGlyphsConfig,
    ) -> String {
        let mut out = String::new();
        for_each_spaced_block(blocks, |item| match item {
            SpacedBlock::Text(text) => out.push_str(text),
            SpacedBlock::Attachment(block) => {
                let token = self.attachment_store.insert(block, glyphs);
                out.push_str(&token);
            }
        });
        out
    }

    fn snap_cursor_past_interior_token(&mut self) {
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.end);
        }
    }

    pub(super) fn backspace_at_cursor(&mut self) {
        if let Some(span) = span_for_backspace(
            self.input.as_str(),
            self.input.cursor(),
            &self.attachment_store,
        ) {
            self.input.replace_range(span.start, span.end, "");
        } else {
            self.input.backspace();
        }
    }

    pub(super) fn delete_at_cursor(&mut self) {
        if let Some(span) = span_for_delete(
            self.input.as_str(),
            self.input.cursor(),
            &self.attachment_store,
        ) {
            self.input.replace_range(span.start, span.end, "");
        } else {
            self.input.delete();
        }
    }

    pub(super) fn move_left(&mut self) {
        self.input.move_left();
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.start);
        }
    }

    pub(super) fn move_right(&mut self) {
        self.input.move_right();
        if let Some(span) = self.token_span_containing(self.input.cursor()) {
            self.input.set_cursor(span.end);
        }
    }

    pub(super) fn move_up(&mut self) -> bool {
        if !self.input.move_up() {
            return false;
        }
        self.snap_cursor_to_nearest_token_boundary();
        true
    }

    pub(super) fn move_down(&mut self) -> bool {
        if !self.input.move_down() {
            return false;
        }
        self.snap_cursor_to_nearest_token_boundary();
        true
    }

    fn snap_cursor_to_nearest_token_boundary(&mut self) {
        let cursor = self.input.cursor();
        if let Some(span) = self.token_span_containing(cursor) {
            let target = if cursor - span.start <= span.end - cursor {
                span.start
            } else {
                span.end
            };
            self.input.set_cursor(target);
        }
    }

    pub(super) fn move_word_left(&mut self) {
        let target = self.word_left_boundary();
        self.input.set_cursor(target);
    }

    pub(super) fn move_word_right(&mut self) {
        let target = self.word_right_boundary();
        self.input.set_cursor(target);
    }

    pub(super) fn kill_word_left(&mut self) {
        let cursor = self.input.cursor();
        let start = self.word_left_boundary();
        self.input.kill_range(start, cursor);
    }

    pub(super) fn kill_word_right(&mut self) {
        let cursor = self.input.cursor();
        let end = self.word_right_boundary();
        self.input.kill_range(cursor, end);
    }

    fn word_left_boundary(&self) -> usize {
        let target = self.input.word_left_offset();
        self.token_span_containing(target)
            .map_or(target, |span| span.start)
    }

    fn word_right_boundary(&self) -> usize {
        let target = self.input.word_right_offset();
        self.token_span_containing(target)
            .map_or(target, |span| span.end)
    }

    fn token_span_containing(&self, offset: usize) -> Option<InlineTokenSpan> {
        span_containing(self.input.as_str(), offset, &self.attachment_store)
    }

    pub(super) fn history_prev(&mut self) {
        if let Some(entry) = self.history.prev(self.input.as_str()) {
            self.input.set_text(entry);
        }
    }

    pub(super) fn history_next(&mut self) -> bool {
        let Some(entry) = self.history.next() else {
            return false;
        };
        self.input.set_text(entry);
        true
    }

    pub(super) fn reset_history_browsing(&mut self) {
        self.history.reset_browsing();
    }
}

#[derive(Debug, Default)]
pub(super) struct StatuslineState {
    pub(super) config: StatusLineConfig,
    pub(super) cached: RenderedStatusline,
}

#[derive(Debug, Default)]
pub(super) struct UsageState {
    pub(super) usage: Usage,
    pub(super) latest_context_tokens: u64,
    pub(super) context_window: Option<u64>,
    pub(super) model_pricing: Option<ModelPricing>,
    pub(super) session_cost_micros: Option<i64>,
    pub(super) today_cost_usd: Option<f64>,
    pub(super) last_output_tokens_per_sec: Option<f64>,
    pub(super) context_metadata: AgentContextMetadata,
}

impl UsageState {
    pub(super) fn record_turn(&mut self, turn: Usage) {
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(turn.input_tokens);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(turn.output_tokens);
        self.usage.reasoning_tokens = self
            .usage
            .reasoning_tokens
            .saturating_add(turn.reasoning_tokens);
        self.usage.cache_read_tokens = self
            .usage
            .cache_read_tokens
            .saturating_add(turn.cache_read_tokens);
        self.usage.cache_write_tokens = self
            .usage
            .cache_write_tokens
            .saturating_add(turn.cache_write_tokens);
        self.latest_context_tokens = turn.context_fill();
        if let Some(turn_cost) = self
            .model_pricing
            .and_then(|pricing| pricing.estimate_cost_micros(&turn))
        {
            self.add_cost_micros(turn_cost);
        }
    }

    pub(super) const fn add_cost_micros(&mut self, delta: i64) {
        let current = match self.session_cost_micros {
            Some(existing) => existing,
            None => 0,
        };
        self.session_cost_micros = Some(current.saturating_add(delta));
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "throughput is a display-only f64 rate in tokens per second"
    )]
    pub(super) fn record_throughput(&mut self, output_tokens: u64, duration_ms: Option<i64>) {
        if output_tokens == 0 {
            return;
        }
        let Some(ms) = duration_ms.filter(|&ms| ms > 0) else {
            return;
        };
        let tps = (output_tokens as f64) / ((ms as f64) / 1000.0);
        self.last_output_tokens_per_sec = tps.is_finite().then_some(tps);
    }

    pub(super) const fn reset_context(&mut self) {
        self.latest_context_tokens = 0;
    }
}

#[derive(Debug)]
pub(super) struct ActivityState {
    status: AppStatus,
    turn_started_at: Option<Instant>,
    elapsed_turn_secs_override: Option<u64>,
    spinner_tick: usize,
    active_steering: Option<SteeringSender>,
    last_activity_at: Instant,
    last_typing_at: Option<Instant>,
    idle_compacted_this_window: bool,
    recapped_this_window: bool,
}

impl Default for ActivityState {
    fn default() -> Self {
        Self {
            status: AppStatus::Idle,
            turn_started_at: None,
            elapsed_turn_secs_override: None,
            spinner_tick: 0,
            active_steering: None,
            last_activity_at: Instant::now(),
            last_typing_at: None,
            idle_compacted_this_window: false,
            recapped_this_window: false,
        }
    }
}

impl ActivityState {
    pub(super) fn start_turn(&mut self, now: Instant) {
        self.status = AppStatus::Thinking;
        self.turn_started_at = Some(now);
        self.spinner_tick = 0;
        self.active_steering = None;
    }

    pub(super) fn set_busy(&mut self, status: AppStatus, now: Instant) {
        debug_assert!(!matches!(status, AppStatus::Idle));
        if self.turn_started_at.is_none() {
            self.turn_started_at = Some(now);
            self.spinner_tick = 0;
        }
        self.status = status;
    }

    pub(super) fn clear_busy(&mut self) {
        self.status = AppStatus::Idle;
        self.turn_started_at = None;
        self.spinner_tick = 0;
        self.active_steering = None;
    }

    pub(super) fn set_active_steering(&mut self, steering: Option<SteeringSender>) {
        self.active_steering = steering;
    }

    pub(super) const fn active_steering(&self) -> Option<&SteeringSender> {
        self.active_steering.as_ref()
    }

    pub(super) fn pending_steering(&self) -> Vec<SteeringMessage> {
        self.active_steering
            .as_ref()
            .map(SteeringSender::snapshot)
            .unwrap_or_default()
            .into_iter()
            .filter(|msg| msg.origin == SteeringOrigin::User)
            .collect()
    }

    pub(super) fn take_pending_steering(&mut self) -> Vec<SteeringMessage> {
        let Some(sender) = self.active_steering.take() else {
            return Vec::new();
        };
        let mut drained = Vec::new();
        while let Some((msg, _mode)) = sender.pop_last() {
            if !msg.is_empty() {
                drained.push(msg);
            }
        }
        drained.reverse();
        drained
    }

    pub(super) const fn is_busy(&self) -> bool {
        !matches!(self.status, AppStatus::Idle)
    }

    pub(super) const fn status(&self) -> &AppStatus {
        &self.status
    }

    pub(super) const fn turn_started_at(&self) -> Option<Instant> {
        self.turn_started_at
    }

    pub(super) const fn last_activity_at(&self) -> Instant {
        self.last_activity_at
    }

    pub(super) const fn record_activity(&mut self, now: Instant) {
        self.last_activity_at = now;
        self.idle_compacted_this_window = false;
        self.recapped_this_window = false;
    }

    pub(super) const fn record_typing(&mut self, now: Instant) {
        self.last_typing_at = Some(now);
    }

    pub(super) const fn clear_typing(&mut self) {
        self.last_typing_at = None;
    }

    pub(super) fn take_recent_typing(&mut self, now: Instant, window: Duration) -> bool {
        self.last_typing_at
            .take()
            .is_some_and(|typed_at| now.saturating_duration_since(typed_at) < window)
    }

    pub(super) fn idle_compaction_deadline(&self, timeout: Duration) -> Option<Instant> {
        (!self.idle_compacted_this_window).then(|| self.last_activity_at + timeout)
    }

    pub(super) const fn mark_idle_compacted(&mut self) {
        self.idle_compacted_this_window = true;
    }

    pub(super) fn is_return_recap_due(&self, now: Instant, threshold: Duration) -> bool {
        !self.recapped_this_window
            && now.saturating_duration_since(self.last_activity_at) >= threshold
    }

    pub(super) const fn mark_recapped(&mut self) {
        self.recapped_this_window = true;
    }

    pub(super) fn elapsed_turn_secs(&self, now: Instant) -> Option<u64> {
        if let Some(secs) = self.elapsed_turn_secs_override {
            return Some(secs);
        }
        self.turn_started_at
            .map(|started| now.saturating_duration_since(started).as_secs())
    }

    pub(super) const fn set_elapsed_turn_secs_override(&mut self, secs: Option<u64>) {
        self.elapsed_turn_secs_override = secs;
    }

    pub(super) const fn spinner_tick(&self) -> usize {
        self.spinner_tick
    }

    pub(super) const fn tick_spinner(&mut self) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
    }

    #[cfg(test)]
    pub(super) const fn set_turn_started_at(&mut self, started_at: Option<Instant>) {
        self.turn_started_at = started_at;
    }
}

pub(super) struct DebugOpaque<T: ?Sized>(pub(super) Arc<T>);

impl<T: ?Sized> fmt::Debug for DebugOpaque<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(std::any::type_name::<T>())
    }
}

#[derive(Debug)]
pub(super) struct ThemeState {
    pub(super) theme: Theme,
    pub(super) active_name: String,
    pub(super) dir: Option<PathBuf>,
    pub(super) dir_is_config_local: bool,
    pub(super) tui_layers: Option<TuiOverrideLayers>,
}

impl Default for ThemeState {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            active_name: Theme::builtin_names()[0].to_owned(),
            dir: None,
            dir_is_config_local: true,
            tui_layers: None,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct PluginRuntimeState {
    pub(super) hint_rx: Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
    pub(super) lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
    pub(super) task_event_rx: Option<mpsc::UnboundedReceiver<PluginTaskEvent>>,
    pub(super) notice_rx: Option<mpsc::UnboundedReceiver<PluginNoticeEvent>>,
    pub(super) restarting: Vec<PluginRestartStatus>,
    pub(super) reloading: BTreeSet<String>,
    pub(super) restarting_services: BTreeSet<(String, String)>,
    pub(super) unavailable: BTreeMap<String, Option<String>>,
    pub(super) reloader: Option<DebugOpaque<dyn PluginReloader>>,
    pub(super) startup_load: bool,
    pub(super) load_kind: Option<PluginLoadKind>,
}

#[derive(Debug)]
pub(super) struct PermissionQueue {
    pub(super) rx: Option<PermissionRequestReceiver>,
    pub(super) active: Option<(u64, PendingPermissionRequest)>,
    pub(super) queued: VecDeque<PendingPermissionRequest>,
    pub(super) next_id: u64,
}

impl Default for PermissionQueue {
    fn default() -> Self {
        Self {
            rx: None,
            active: None,
            queued: VecDeque::new(),
            next_id: 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ExpandState, ScrollState, TopScrollState};

    #[test]
    fn scroll_state_unread_tracking_and_clearing() {
        let scroll = ScrollState::new();
        assert!(!scroll.is_scrolled_up());
        assert!(!scroll.has_unread());

        scroll.record_unread_delta(1, 3, 1, 3);
        assert!(!scroll.has_unread());

        scroll.scroll_by(4, true);
        assert!(scroll.is_scrolled_up());

        scroll.record_unread_delta(3, 3, 3, 4);
        assert!(scroll.has_unread_stream());
        assert_eq!(scroll.unread_entries(), 0);
        assert!(scroll.has_unread());

        scroll.record_unread_delta(3, 5, 4, 6);
        assert_eq!(scroll.unread_entries(), 2);

        scroll.scroll_to_bottom();
        assert!(!scroll.is_scrolled_up());
        assert!(!scroll.has_unread());

        scroll.set_offset(3);
        scroll.record_unread_delta(5, 6, 6, 7);
        assert_eq!(scroll.unread_entries(), 1);
        assert_eq!(scroll.clamp(0), 0);
        assert!(!scroll.has_unread());

        scroll.set_offset(2);
        scroll.record_unread_delta(6, 7, 7, 8);
        scroll.scroll_by(2, false);
        assert!(!scroll.has_unread());
    }

    #[test]
    fn top_scroll_reset_clears_stale_viewport_and_max_scroll() {
        let scroll = TopScrollState::default();
        _ = scroll.record_viewport(24, 120);
        scroll.scroll_by(40, false);
        assert_eq!(scroll.offset(), 40);
        assert_eq!(scroll.max_scroll(), 120);
        assert_eq!(scroll.viewport_height(), 24);

        let clamped = scroll.clamp(15);
        assert_eq!(clamped, 15);
        assert_eq!(scroll.max_scroll(), 15);

        scroll.reset();
        assert_eq!(scroll.offset(), 0);
        assert_eq!(scroll.max_scroll(), 0);
        assert_eq!(scroll.viewport_height(), 0);
    }

    #[test]
    fn expand_state_toggles_per_entry_clears_on_global_and_maintains_index_invariants() {
        let mut expand = ExpandState::default();
        assert!(!expand.default_expanded());
        assert!(!expand.is_expanded(0));
        assert!(!expand.is_expanded(1));

        expand.toggle_entry(1);
        assert!(!expand.is_expanded(0));
        assert!(expand.is_expanded(1));

        expand.toggle_entry(1);
        assert!(!expand.is_expanded(1));

        expand.toggle_entry(0);
        expand.toggle_entry(2);
        expand.toggle_entry(4);
        expand.remove_at(2);
        assert!(expand.is_expanded(0));
        assert!(!expand.is_expanded(1));
        assert!(!expand.is_expanded(2));
        assert!(expand.is_expanded(3));
        assert!(!expand.is_expanded(4));

        expand.truncate(3);
        assert!(expand.is_expanded(0));
        assert!(!expand.is_expanded(3));

        expand.toggle_all();
        assert!(expand.default_expanded());
        assert!(expand.is_expanded(0));
        assert!(expand.is_expanded(1));

        expand.toggle_entry(1);
        assert!(expand.is_expanded(0));
        assert!(!expand.is_expanded(1));

        expand.set_default(false);
        assert!(!expand.default_expanded());
        assert!(!expand.is_expanded(0));
        assert!(!expand.is_expanded(1));

        // Focus group overrides maintain the same index invariants and clear on view transitions.
        expand.toggle_focus();
        assert_eq!(expand.view(), super::TranscriptViewMode::Focus);
        expand.toggle_group(1);
        expand.toggle_group(3);
        expand.toggle_group(5);
        assert!(expand.overrides().is_group_expanded(1));
        assert!(expand.overrides().is_group_expanded(3));
        assert!(expand.overrides().is_group_expanded(5));

        expand.remove_at(3);
        assert!(expand.overrides().is_group_expanded(1));
        assert!(!expand.overrides().is_group_expanded(3));
        assert!(expand.overrides().is_group_expanded(4));

        expand.truncate(4);
        assert!(expand.overrides().is_group_expanded(1));
        assert!(!expand.overrides().is_group_expanded(4));

        expand.prune_before(2);
        assert!(!expand.overrides().is_group_expanded(1));

        expand.toggle_group(2);
        assert!(expand.overrides().is_group_expanded(2));
        expand.toggle_focus();
        assert_eq!(expand.view(), super::TranscriptViewMode::Normal);
        assert!(!expand.overrides().is_group_expanded(2));
    }
}
