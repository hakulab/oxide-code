//! Per-entry wrapped line cache and O(log N + viewport) assembly for transcript surfaces.

use std::time::Instant;

use ox_protocol::tui::TranscriptViewMode;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::{CodeBlockId, ExpandOverrides, ToolCallStatus, TrackedEntries, TranscriptEntry};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::ui::is_focus_collapsible;
use crate::render::ui::tool_call::format_duration;
use crate::style::config::{Density, TuiGlyphsConfig, TuiPrefixesConfig};
use crate::style::theme::Theme;

const FOCUS_CHILD_INDENT: usize = 3;

#[derive(Clone, Copy)]
pub(crate) struct EntryRenderRequest<'a> {
    pub(crate) idx: usize,
    pub(crate) entry: &'a TranscriptEntry,
    pub(crate) expanded: bool,
    pub(crate) selected: bool,
    pub(crate) rewind_file_count: usize,
    pub(crate) width: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TranscriptStyleKey {
    pub(crate) width: u16,
    pub(crate) density: Density,
    pub(crate) prefixes: TuiPrefixesConfig,
    pub(crate) glyphs: TuiGlyphsConfig,
    pub(crate) theme: Theme,
    pub(crate) copy_buttons: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct TranscriptStyleView<'a> {
    pub(crate) width: u16,
    pub(crate) density: Density,
    pub(crate) prefixes: &'a TuiPrefixesConfig,
    pub(crate) glyphs: &'a TuiGlyphsConfig,
    pub(crate) theme: &'a Theme,
    pub(crate) copy_buttons: bool,
}

impl TranscriptStyleView<'_> {
    fn matches(&self, cached: &TranscriptStyleKey) -> bool {
        self.width == cached.width
            && self.density == cached.density
            && self.copy_buttons == cached.copy_buttons
            && self.prefixes == &cached.prefixes
            && self.glyphs == &cached.glyphs
            && self.theme == &cached.theme
    }

    fn to_owned(self) -> TranscriptStyleKey {
        TranscriptStyleKey {
            width: self.width,
            density: self.density,
            prefixes: self.prefixes.clone(),
            glyphs: self.glyphs.clone(),
            theme: self.theme.clone(),
            copy_buttons: self.copy_buttons,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CachedCodeBlockHit {
    pub(crate) row: usize,
    pub(crate) col_offset: usize,
    pub(crate) width: usize,
    pub(crate) id: CodeBlockId,
    pub(crate) code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CachedActionHit {
    pub(crate) row: usize,
    pub(crate) col_offset: usize,
    pub(crate) width: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct RenderedCachedEntry {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) code_hits: Vec<CachedCodeBlockHit>,
    pub(crate) show_all_hit: Option<CachedActionHit>,
    pub(crate) toggleable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FocusGroupMeta {
    anchor: usize,
    expanded: bool,
    header_lines: usize,
    is_last: bool,
    indent_cols: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusRole {
    Normal,
    CollapsedAnchor {
        run_end: usize,
        anchor: usize,
    },
    CollapsedMember {
        anchor: usize,
    },
    ExpandedAnchor {
        run_end: usize,
        anchor: usize,
        is_last: bool,
    },
    ExpandedMember {
        anchor: usize,
        is_last: bool,
    },
}

#[derive(Debug, Clone)]
struct CachedEntry {
    rev: u64,
    expanded: bool,
    selected: bool,
    rewind_file_count: usize,
    copied_block_idx: Option<usize>,
    running_snapshot: Option<(String, Option<String>)>,
    focus_group: Option<FocusGroupMeta>,
    focus_group_rev: u64,
    lines: Vec<Line<'static>>,
    code_hits: Vec<CachedCodeBlockHit>,
    show_all_hit: Option<CachedActionHit>,
    toggleable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntrySpan {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct TranscriptCacheSync<'a> {
    pub(crate) tracked: &'a TrackedEntries,
    pub(crate) slice_start: usize,
    pub(crate) entry_offset: usize,
    pub(crate) hidden_turns: usize,
    pub(crate) transcript_view: TranscriptViewMode,
    pub(crate) expand_overrides: &'a ExpandOverrides,
    pub(crate) surface_copied_block: Option<CodeBlockId>,
    pub(crate) highlight_user_turn: Option<usize>,
    pub(crate) rewind_file_counts: &'a [usize],
    pub(crate) style: TranscriptStyleView<'a>,
    pub(crate) running_glyph: &'a str,
    pub(crate) now: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct TranscriptRenderCache {
    style: Option<TranscriptStyleKey>,
    entry_offset: usize,
    hidden_turns: usize,
    was_empty: bool,
    collection_rev: u64,
    expand_rev: u64,
    transcript_view: TranscriptViewMode,
    copied_block: Option<CodeBlockId>,
    highlight_user_turn: Option<usize>,
    rewind_file_counts: Vec<usize>,
    preamble: Vec<Line<'static>>,
    entries: Vec<CachedEntry>,
    offsets: Vec<EntrySpan>,
    running_indices: Vec<usize>,
    entry_turn_indices: Vec<Option<usize>>,
    selected_entry_idx: Option<usize>,
    total_lines: usize,
    #[cfg(test)]
    render_count: usize,
}

impl TranscriptRenderCache {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn clear(&mut self) {
        self.style = None;
        self.entry_offset = 0;
        self.hidden_turns = 0;
        self.was_empty = false;
        self.collection_rev = 0;
        self.expand_rev = 0;
        self.transcript_view = TranscriptViewMode::Normal;
        self.copied_block = None;
        self.highlight_user_turn = None;
        self.rewind_file_counts.clear();
        self.preamble.clear();
        self.entries.clear();
        self.offsets.clear();
        self.running_indices.clear();
        self.entry_turn_indices.clear();
        self.selected_entry_idx = None;
        self.total_lines = 0;
    }

    #[must_use]
    pub(crate) const fn total_lines(&self) -> usize {
        self.total_lines
    }

    #[must_use]
    pub(crate) fn selected_wrapped_start(&self) -> Option<usize> {
        self.selected_entry_idx
            .and_then(|idx| self.offsets.get(idx))
            .map(|span| span.start)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn render_count(&self) -> usize {
        self.render_count
    }

    #[cfg(test)]
    pub(crate) const fn reset_render_count(&mut self) {
        self.render_count = 0;
    }

    pub(crate) fn sync<FEntry, FPreamble, FFocusSummary>(
        &mut self,
        sync: TranscriptCacheSync<'_>,
        mut render_entry: FEntry,
        render_preamble: FPreamble,
        mut render_focus_summary: FFocusSummary,
    ) where
        FEntry: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
        FPreamble: FnOnce() -> Vec<Line<'static>>,
        FFocusSummary: FnMut(&[TranscriptEntry], bool) -> Vec<Line<'static>>,
    {
        let slice_start = sync.slice_start.min(sync.tracked.len());
        let entries = &sync.tracked.as_slice()[slice_start..];
        let entry_revs = sync.tracked.revs_from(slice_start);
        let collection_rev = sync.tracked.collection_rev();
        let expand_rev = sync.expand_overrides.revision();
        let style_changed = !self
            .style
            .as_ref()
            .is_some_and(|cached| sync.style.matches(cached));
        let offset_changed = self.entry_offset != sync.entry_offset;
        let view_changed = self.transcript_view != sync.transcript_view;

        let all_clean = !style_changed
            && !offset_changed
            && !view_changed
            && self.hidden_turns == sync.hidden_turns
            && self.was_empty == entries.is_empty()
            && self.entries.len() == entries.len()
            && self.collection_rev == collection_rev
            && self.expand_rev == expand_rev
            && self.copied_block == sync.surface_copied_block
            && self.highlight_user_turn == sync.highlight_user_turn
            && self.rewind_file_counts.as_slice() == sync.rewind_file_counts;

        if all_clean {
            self.sync_running_tools(entries, sync, &mut render_entry);
            return;
        }

        let preamble_dirty = style_changed
            || offset_changed
            || self.hidden_turns != sync.hidden_turns
            || self.was_empty != entries.is_empty();

        if style_changed || offset_changed || view_changed {
            self.entries.clear();
            self.offsets.clear();
            if style_changed {
                self.style = Some(sync.style.to_owned());
            }
            self.entry_offset = sync.entry_offset;
            self.transcript_view = sync.transcript_view;
        }

        let mut first_dirty_offset = self.entries.len().min(entries.len());
        if preamble_dirty {
            self.preamble = render_preamble();
            self.hidden_turns = sync.hidden_turns;
            self.was_empty = entries.is_empty();
            first_dirty_offset = 0;
        }

        if entries.len() < self.entries.len() {
            self.entries.truncate(entries.len());
            first_dirty_offset = first_dirty_offset.min(entries.len());
        }

        let first_entry_dirty = self.sync_entries(
            entries,
            entry_revs,
            sync,
            &mut render_entry,
            &mut render_focus_summary,
        );
        first_dirty_offset = first_dirty_offset.min(first_entry_dirty);

        self.collection_rev = collection_rev;
        self.expand_rev = expand_rev;
        self.transcript_view = sync.transcript_view;
        self.copied_block = sync.surface_copied_block;
        self.highlight_user_turn = sync.highlight_user_turn;
        self.rewind_file_counts.clear();
        self.rewind_file_counts
            .extend_from_slice(sync.rewind_file_counts);

        let rebuild_start = first_dirty_offset.min(self.offsets.len());
        self.rebuild_offsets_from(rebuild_start, sync.style.density);
    }

    pub(crate) fn collect_viewport(
        &self,
        visible_start: usize,
        inner_height: usize,
        area: Rect,
        hits: &mut HitMap,
    ) -> Vec<Line<'static>> {
        let visible_end = visible_start
            .saturating_add(inner_height)
            .min(self.total_lines);
        if visible_start >= visible_end || inner_height == 0 {
            return Vec::new();
        }

        let mut visible = Vec::with_capacity(visible_end - visible_start);
        let mut cursor = visible_start;

        if cursor < self.preamble.len() {
            let end = visible_end.min(self.preamble.len());
            visible.extend(self.preamble[cursor..end].iter().cloned());
            cursor = end;
        }
        if cursor >= visible_end {
            return visible;
        }

        let first_idx = self.offsets.partition_point(|span| span.end <= cursor);
        for idx in first_idx..self.entries.len() {
            if cursor >= visible_end {
                break;
            }
            let span = self.offsets[idx];
            if span.start > cursor {
                let gap_end = span.start.min(visible_end);
                visible.resize_with(visible.len() + (gap_end - cursor), Line::default);
                cursor = gap_end;
                if cursor >= visible_end {
                    break;
                }
            }

            let vis_start = span.start.max(visible_start);
            let vis_end = span.end.min(visible_end);
            if vis_start >= vis_end {
                continue;
            }

            let entry = &self.entries[idx];
            let local_start = vis_start - span.start;
            let local_end = vis_end - span.start;
            visible.extend(entry.lines[local_start..local_end].iter().cloned());
            cursor = vis_end;

            let abs_idx = self.entry_offset + idx;
            let rel_y = u16::try_from(vis_start - visible_start).unwrap_or(u16::MAX);
            let height = u16::try_from(vis_end - vis_start).unwrap_or(u16::MAX);
            let entry_rect = Rect::new(area.x, area.y.saturating_add(rel_y), area.width, height);

            if let Some(group) = entry.focus_group {
                push_focus_group_hits(
                    hits,
                    group,
                    FocusHitContext {
                        toggleable: entry.toggleable,
                        area,
                        span_start: span.start,
                        visible_start,
                        local_start,
                        local_end,
                        entry_rect,
                        abs_idx,
                    },
                );
            } else if entry.toggleable {
                hits.push(entry_rect, HitTarget::TranscriptToggleEntry(abs_idx));
            }
            if self.highlight_user_turn.is_some()
                && let Some(turn_idx) = self.entry_turn_indices.get(idx).copied().flatten()
            {
                hits.push(entry_rect, HitTarget::RewindTurn(turn_idx));
            }
            if let Some(action) = entry.show_all_hit {
                let abs_row = span.start + action.row;
                if abs_row >= visible_start && abs_row < visible_end {
                    hits.push_row_span(
                        area,
                        abs_row - visible_start,
                        action.col_offset,
                        action.width,
                        HitTarget::TranscriptShowAll(abs_idx),
                    );
                }
            }
            for hit in &entry.code_hits {
                let abs_row = span.start + hit.row;
                if abs_row >= visible_start && abs_row < visible_end {
                    hits.push_code_block_copy(
                        area,
                        abs_row - visible_start,
                        hit.col_offset,
                        hit.width,
                        hit.id,
                        hit.code.clone(),
                    );
                }
            }
        }

        visible
    }

    fn sync_running_tools<FEntry>(
        &mut self,
        entries: &[TranscriptEntry],
        sync: TranscriptCacheSync<'_>,
        render_entry: &mut FEntry,
    ) where
        FEntry: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
    {
        if self.running_indices.is_empty() {
            return;
        }
        let mut first_dirty_offset = self.entries.len();
        for &idx in &self.running_indices {
            let entry = &entries[idx];
            let snapshot = running_tool_snapshot(entry, sync.running_glyph, sync.now);
            if self.entries[idx].running_snapshot != snapshot {
                let cached = &mut self.entries[idx];
                let rendered = render_entry(EntryRenderRequest {
                    idx,
                    entry,
                    expanded: cached.expanded,
                    selected: cached.selected,
                    rewind_file_count: cached.rewind_file_count,
                    width: sync.style.width,
                });
                cached.running_snapshot = snapshot;
                cached.lines = rendered.lines;
                cached.code_hits = rendered.code_hits;
                cached.show_all_hit = rendered.show_all_hit;
                cached.toggleable = rendered.toggleable;
                #[cfg(test)]
                {
                    self.render_count += 1;
                }
                first_dirty_offset = first_dirty_offset.min(idx);
            }
        }
        if first_dirty_offset < self.entries.len() {
            self.rebuild_offsets_from(first_dirty_offset, sync.style.density);
        }
    }

    fn sync_entries<FEntry, FFocusSummary>(
        &mut self,
        entries: &[TranscriptEntry],
        entry_revs: &[u64],
        sync: TranscriptCacheSync<'_>,
        render_entry: &mut FEntry,
        render_focus_summary: &mut FFocusSummary,
    ) -> usize
    where
        FEntry: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
        FFocusSummary: FnMut(&[TranscriptEntry], bool) -> Vec<Line<'static>>,
    {
        self.running_indices.clear();
        self.entry_turn_indices.clear();
        self.entry_turn_indices.reserve(entries.len());
        self.selected_entry_idx = None;

        let focus_active =
            sync.transcript_view == TranscriptViewMode::Focus && sync.highlight_user_turn.is_none();
        let focus_roles = compute_focus_roles(
            entries,
            sync.entry_offset,
            focus_active,
            sync.expand_overrides,
        );

        let mut first_dirty_offset = entries.len();
        let mut next_turn_idx = 0usize;
        for (idx, entry) in entries.iter().enumerate() {
            let abs_idx = sync.entry_offset + idx;
            let is_turn = entry.is_user_turn_entry();
            let turn_idx = if is_turn {
                let current = next_turn_idx;
                next_turn_idx += 1;
                Some(current)
            } else {
                None
            };
            self.entry_turn_indices.push(turn_idx);

            let selected = is_turn
                && sync.highlight_user_turn.is_some()
                && sync.highlight_user_turn == turn_idx;
            if selected {
                self.selected_entry_idx = Some(idx);
            }

            let rewind_file_count = turn_idx
                .and_then(|t| sync.rewind_file_counts.get(t).copied())
                .unwrap_or(0);

            let entry_default_expanded = sync.transcript_view == TranscriptViewMode::Expanded
                || matches!(entry, TranscriptEntry::Recap { .. });
            let args = EntryRenderArgs {
                expanded: sync
                    .expand_overrides
                    .is_expanded(entry_default_expanded, abs_idx),
                selected,
                rewind_file_count,
                copied_block_idx: sync
                    .surface_copied_block
                    .and_then(|copied| (copied.entry_idx == abs_idx).then_some(copied.block_idx)),
            };

            let role = focus_roles[idx];
            if !matches!(role, FocusRole::Normal) {
                let dirty = self.sync_focus_entry(
                    role,
                    FocusSyncInput {
                        idx,
                        entries,
                        entry_revs,
                        args,
                        style: sync.style,
                    },
                    render_entry,
                    render_focus_summary,
                );
                if dirty {
                    first_dirty_offset = first_dirty_offset.min(idx);
                }
                continue;
            }

            let running_snapshot = running_tool_snapshot(entry, sync.running_glyph, sync.now);
            if running_snapshot.is_some() {
                self.running_indices.push(idx);
            }

            let entry_rev = entry_revs[idx];
            if self.entries.get(idx).is_some_and(|cached| {
                cached.matches_args(entry_rev, args)
                    && cached.running_snapshot == running_snapshot
                    && cached.focus_group.is_none()
            }) {
                continue;
            }

            let rendered = render_entry(EntryRenderRequest {
                idx,
                entry,
                expanded: args.expanded,
                selected: args.selected,
                rewind_file_count: args.rewind_file_count,
                width: sync.style.width,
            });
            self.store_cached_entry(
                idx,
                CachedEntry::from_rendered(entry_rev, args, running_snapshot, None, 0, rendered),
            );
            first_dirty_offset = first_dirty_offset.min(idx);
        }
        first_dirty_offset
    }

    fn sync_focus_entry<FEntry, FFocusSummary>(
        &mut self,
        role: FocusRole,
        input: FocusSyncInput<'_>,
        render_entry: &mut FEntry,
        render_focus_summary: &mut FFocusSummary,
    ) -> bool
    where
        FEntry: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
        FFocusSummary: FnMut(&[TranscriptEntry], bool) -> Vec<Line<'static>>,
    {
        let FocusSyncInput {
            idx,
            entries,
            entry_revs,
            ..
        } = input;
        match role {
            FocusRole::CollapsedAnchor { run_end, anchor } => {
                let run_rev = hash_entry_revs(&entry_revs[idx..run_end]);
                if self.entries.get(idx).is_some_and(|cached| {
                    cached
                        .focus_group
                        .is_some_and(|fg| fg.anchor == anchor && !fg.expanded)
                        && cached.focus_group_rev == run_rev
                }) {
                    return false;
                }
                let lines = render_focus_summary(&entries[idx..run_end], false);
                let header_lines = lines.len();
                self.store_cached_entry(
                    idx,
                    CachedEntry::focus_collapsed(
                        entry_revs[idx],
                        anchor,
                        header_lines,
                        run_rev,
                        lines,
                    ),
                );
                true
            }
            FocusRole::CollapsedMember { anchor } => {
                let meta = FocusGroupMeta {
                    anchor,
                    expanded: false,
                    header_lines: 0,
                    is_last: false,
                    indent_cols: 0,
                };
                if self.entries.get(idx).is_some_and(|cached| {
                    cached.focus_group == Some(meta) && cached.lines.is_empty()
                }) {
                    return false;
                }
                self.store_cached_entry(
                    idx,
                    CachedEntry::focus_collapsed(entry_revs[idx], anchor, 0, 0, Vec::new()),
                );
                true
            }
            FocusRole::ExpandedAnchor {
                run_end,
                anchor,
                is_last,
            } => self.sync_focus_expanded_entry(
                input,
                Some(run_end),
                anchor,
                is_last,
                render_entry,
                render_focus_summary,
            ),
            FocusRole::ExpandedMember { anchor, is_last } => self.sync_focus_expanded_entry(
                input,
                None,
                anchor,
                is_last,
                render_entry,
                render_focus_summary,
            ),
            FocusRole::Normal => false,
        }
    }

    fn sync_focus_expanded_entry<FEntry, FFocusSummary>(
        &mut self,
        input: FocusSyncInput<'_>,
        run_end: Option<usize>,
        anchor: usize,
        is_last: bool,
        render_entry: &mut FEntry,
        render_focus_summary: &mut FFocusSummary,
    ) -> bool
    where
        FEntry: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
        FFocusSummary: FnMut(&[TranscriptEntry], bool) -> Vec<Line<'static>>,
    {
        let FocusSyncInput {
            idx,
            entries,
            entry_revs,
            args,
            style,
        } = input;
        let indent_cols = focus_child_indent(style.width);
        let child_width = style
            .width
            .saturating_sub(u16::try_from(indent_cols).unwrap_or(u16::MAX));
        let run_rev = run_end.map_or(0, |end| hash_entry_revs(&entry_revs[idx..end]));
        let entry_rev = entry_revs[idx];
        if self.entries.get(idx).is_some_and(|cached| {
            cached.matches_args(entry_rev, args)
                && cached.running_snapshot.is_none()
                && cached.focus_group.is_some_and(|fg| {
                    fg.anchor == anchor
                        && fg.expanded
                        && fg.is_last == is_last
                        && fg.indent_cols == indent_cols
                        && (fg.header_lines == 0) == run_end.is_none()
                })
                && cached.focus_group_rev == run_rev
        }) {
            return false;
        }
        let mut rendered = render_entry(EntryRenderRequest {
            idx,
            entry: &entries[idx],
            expanded: args.expanded,
            selected: args.selected,
            rewind_file_count: args.rewind_file_count,
            width: child_width,
        });
        apply_focus_child_prefix(
            &mut rendered,
            is_last,
            indent_cols,
            style.glyphs.is_ascii(),
            style.theme.chrome.border,
        );
        let header_lines = if let Some(end) = run_end {
            let mut lines = render_focus_summary(&entries[idx..end], true);
            let header_lines = lines.len();
            for hit in &mut rendered.code_hits {
                hit.row += header_lines;
            }
            if let Some(hit) = &mut rendered.show_all_hit {
                hit.row += header_lines;
            }
            lines.extend(rendered.lines);
            rendered.lines = lines;
            header_lines
        } else {
            0
        };
        let focus_group = Some(FocusGroupMeta {
            anchor,
            expanded: true,
            header_lines,
            is_last,
            indent_cols,
        });
        self.store_cached_entry(
            idx,
            CachedEntry::from_rendered(entry_rev, args, None, focus_group, run_rev, rendered),
        );
        true
    }

    fn store_cached_entry(&mut self, idx: usize, next_cached: CachedEntry) {
        if idx < self.entries.len() {
            self.entries[idx] = next_cached;
        } else {
            self.entries.push(next_cached);
        }
        #[cfg(test)]
        {
            self.render_count += 1;
        }
    }

    fn rebuild_offsets_from(&mut self, start_idx: usize, density: Density) {
        self.offsets.truncate(start_idx);
        let mut cursor = if start_idx == 0 {
            self.preamble.len()
        } else {
            self.offsets[start_idx - 1].end
        };
        let mut prev_visible_idx = self.offsets[..start_idx]
            .iter()
            .rposition(|span| span.end > span.start);

        for idx in start_idx..self.entries.len() {
            let line_count = self.entries[idx].lines.len();
            if line_count == 0 {
                self.offsets.push(EntrySpan {
                    start: cursor,
                    end: cursor,
                });
                continue;
            }
            if let Some(prev_idx) = prev_visible_idx
                && density == Density::Normal
                && !shares_expanded_focus_group(&self.entries[prev_idx], &self.entries[idx])
            {
                cursor = cursor.saturating_add(1);
            }
            let start = cursor;
            let end = start.saturating_add(line_count);
            self.offsets.push(EntrySpan { start, end });
            cursor = end;
            prev_visible_idx = Some(idx);
        }
        self.total_lines = cursor;
    }
}

#[derive(Clone, Copy)]
struct EntryRenderArgs {
    expanded: bool,
    selected: bool,
    rewind_file_count: usize,
    copied_block_idx: Option<usize>,
}

impl CachedEntry {
    fn matches_args(&self, rev: u64, args: EntryRenderArgs) -> bool {
        self.rev == rev
            && self.expanded == args.expanded
            && self.selected == args.selected
            && self.rewind_file_count == args.rewind_file_count
            && self.copied_block_idx == args.copied_block_idx
    }

    fn from_rendered(
        rev: u64,
        args: EntryRenderArgs,
        running_snapshot: Option<(String, Option<String>)>,
        focus_group: Option<FocusGroupMeta>,
        focus_group_rev: u64,
        rendered: RenderedCachedEntry,
    ) -> Self {
        Self {
            rev,
            expanded: args.expanded,
            selected: args.selected,
            rewind_file_count: args.rewind_file_count,
            copied_block_idx: args.copied_block_idx,
            running_snapshot,
            focus_group,
            focus_group_rev,
            lines: rendered.lines,
            code_hits: rendered.code_hits,
            show_all_hit: rendered.show_all_hit,
            toggleable: rendered.toggleable,
        }
    }

    fn focus_collapsed(
        rev: u64,
        anchor: usize,
        header_lines: usize,
        focus_group_rev: u64,
        lines: Vec<Line<'static>>,
    ) -> Self {
        Self {
            rev,
            expanded: false,
            selected: false,
            rewind_file_count: 0,
            copied_block_idx: None,
            running_snapshot: None,
            focus_group: Some(FocusGroupMeta {
                anchor,
                expanded: false,
                header_lines,
                is_last: false,
                indent_cols: 0,
            }),
            focus_group_rev,
            lines,
            code_hits: Vec::new(),
            show_all_hit: None,
            toggleable: false,
        }
    }
}

#[derive(Clone, Copy)]
struct FocusSyncInput<'a> {
    idx: usize,
    entries: &'a [TranscriptEntry],
    entry_revs: &'a [u64],
    args: EntryRenderArgs,
    style: TranscriptStyleView<'a>,
}

#[derive(Clone, Copy)]
struct FocusHitContext {
    toggleable: bool,
    area: Rect,
    span_start: usize,
    visible_start: usize,
    local_start: usize,
    local_end: usize,
    entry_rect: Rect,
    abs_idx: usize,
}

fn push_focus_group_hits(hits: &mut HitMap, group: FocusGroupMeta, ctx: FocusHitContext) {
    if group.expanded {
        if ctx.local_start < group.header_lines {
            let header_vis_end = ctx.local_end.min(group.header_lines);
            let header_h = u16::try_from(header_vis_end - ctx.local_start).unwrap_or(u16::MAX);
            let header_rect = Rect::new(
                ctx.entry_rect.x,
                ctx.entry_rect.y,
                ctx.entry_rect.width,
                header_h,
            );
            hits.push(
                header_rect,
                HitTarget::TranscriptToggleFocusGroup(group.anchor),
            );
        }
        if ctx.toggleable && ctx.local_end > group.header_lines {
            let body_vis_start = ctx.local_start.max(group.header_lines);
            let body_rel_y =
                u16::try_from((ctx.span_start + body_vis_start).saturating_sub(ctx.visible_start))
                    .unwrap_or(u16::MAX);
            let body_h = u16::try_from(ctx.local_end - body_vis_start).unwrap_or(u16::MAX);
            let indent = u16::try_from(group.indent_cols).unwrap_or(u16::MAX);
            let body_w = ctx.area.width.saturating_sub(indent);
            if body_w > 0 {
                let body_rect = Rect::new(
                    ctx.area.x.saturating_add(indent),
                    ctx.area.y.saturating_add(body_rel_y),
                    body_w,
                    body_h,
                );
                hits.push(body_rect, HitTarget::TranscriptToggleEntry(ctx.abs_idx));
            }
        }
    } else {
        hits.push(
            ctx.entry_rect,
            HitTarget::TranscriptToggleFocusGroup(group.anchor),
        );
    }
}

fn compute_focus_roles(
    entries: &[TranscriptEntry],
    entry_offset: usize,
    focus_active: bool,
    expand_overrides: &ExpandOverrides,
) -> Vec<FocusRole> {
    let mut roles = vec![FocusRole::Normal; entries.len()];
    if !focus_active {
        return roles;
    }
    let mut i = 0;
    while i < entries.len() {
        if !is_focus_collapsible(&entries[i]) {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < entries.len() && is_focus_collapsible(&entries[i]) {
            i += 1;
        }
        let run_end = i;
        let anchor = entry_offset + run_start;
        if expand_overrides.is_group_expanded(anchor) {
            let last_visible_idx = (run_start..run_end)
                .rev()
                .find(|&j| {
                    !matches!(&entries[j], TranscriptEntry::Thinking(t) if t.trim_end().is_empty())
                })
                .unwrap_or(run_end - 1);
            roles[run_start] = FocusRole::ExpandedAnchor {
                run_end,
                anchor,
                is_last: run_start == last_visible_idx,
            };
            for (offset, role) in roles[(run_start + 1)..run_end].iter_mut().enumerate() {
                let member_idx = run_start + 1 + offset;
                *role = FocusRole::ExpandedMember {
                    anchor,
                    is_last: member_idx == last_visible_idx,
                };
            }
        } else {
            roles[run_start] = FocusRole::CollapsedAnchor { run_end, anchor };
            for role in &mut roles[(run_start + 1)..run_end] {
                *role = FocusRole::CollapsedMember { anchor };
            }
        }
    }
    roles
}

const fn focus_child_indent(width: u16) -> usize {
    if (width as usize) <= FOCUS_CHILD_INDENT + 1 {
        0
    } else {
        FOCUS_CHILD_INDENT
    }
}

fn apply_focus_child_prefix(
    rendered: &mut RenderedCachedEntry,
    is_last: bool,
    indent_cols: usize,
    ascii: bool,
    border_style: Style,
) {
    if indent_cols == 0 {
        return;
    }
    let first_prefix = match (ascii, is_last) {
        (false, false) => "├─ ",
        (false, true) => "└─ ",
        (true, false) => "|- ",
        (true, true) => "`- ",
    };
    let cont_prefix = match (ascii, is_last) {
        (false, false) => "│  ",
        (true, false) => "|  ",
        (_, true) => "   ",
    };
    for (row_idx, line) in rendered.lines.iter_mut().enumerate() {
        let prefix = if row_idx == 0 {
            first_prefix
        } else {
            cont_prefix
        };
        line.spans.insert(0, Span::styled(prefix, border_style));
    }
    for hit in &mut rendered.code_hits {
        hit.col_offset += indent_cols;
    }
    if let Some(hit) = &mut rendered.show_all_hit {
        hit.col_offset += indent_cols;
    }
}

const fn shares_expanded_focus_group(prev: &CachedEntry, curr: &CachedEntry) -> bool {
    matches!(
        (prev.focus_group, curr.focus_group),
        (Some(a), Some(b)) if a.expanded && b.expanded && a.anchor == b.anchor
    )
}

fn hash_entry_revs(revs: &[u64]) -> u64 {
    let mut acc = revs.len() as u64;
    for &rev in revs {
        acc = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ rev;
    }
    acc
}

fn running_tool_snapshot(
    entry: &TranscriptEntry,
    running_glyph: &str,
    now: Instant,
) -> Option<(String, Option<String>)> {
    let TranscriptEntry::ToolCall {
        status: ToolCallStatus::Running(_),
        started_at,
        ..
    } = entry
    else {
        return None;
    };
    let duration =
        started_at.and_then(|started| format_duration(now.saturating_duration_since(started)));
    Some((running_glyph.to_owned(), duration))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ox_protocol::tui::TranscriptViewMode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::text::Line;
    use ratatui::widgets::Paragraph;

    use super::{
        CachedActionHit, CachedCodeBlockHit, EntryRenderRequest, RenderedCachedEntry,
        TranscriptCacheSync, TranscriptRenderCache, TranscriptStyleView,
    };
    use crate::app::{
        CodeBlockId, CodeBlockSurface, ExpandOverrides, ToolCallStatus, TrackedEntries,
        TranscriptEntry,
    };
    use crate::render::hit_map::{HitMap, HitTarget};
    use crate::style::config::{Density, TuiConfig, load_builtin_tui_preset, resolve_tui_config};
    use crate::style::theme::Theme;
    use crate::test_support::{buffer_text, line_text};

    #[test]
    fn large_transcript_slices_top_middle_separator_and_bottom_and_records_visible_hits_only() {
        let entry_count = 500usize;
        let lines_per_entry = 21usize;
        let entries = TrackedEntries::from_vec(
            (0..entry_count)
                .map(|idx| TranscriptEntry::System(format!("entry-{idx}")))
                .collect(),
        );

        let mut cache = TranscriptRenderCache::new();
        sync_default_cache(&mut cache, &entries, Density::Normal, |req| {
            let idx = req.idx;
            if idx == 250 {
                return RenderedCachedEntry {
                    lines: Vec::new(),
                    code_hits: Vec::new(),
                    show_all_hit: None,
                    toggleable: false,
                };
            }
            let lines = (0..lines_per_entry)
                .map(|row| Line::raw(format!("e{idx}-r{row}")))
                .collect();
            RenderedCachedEntry {
                lines,
                code_hits: Vec::new(),
                show_all_hit: Some(CachedActionHit {
                    row: lines_per_entry - 1,
                    col_offset: 3,
                    width: 10,
                }),
                toggleable: true,
            }
        });

        let expected_total = (entry_count - 1) * lines_per_entry + (entry_count - 2);
        assert_eq!(cache.total_lines(), expected_total);
        assert!(cache.total_lines() > 10_000);

        let area = Rect::new(0, 0, 80, 6);

        let mut top_hits = HitMap::default();
        let top = cache.collect_viewport(0, 6, area, &mut top_hits);
        let top_texts: Vec<String> = top.iter().map(line_text).collect();
        assert_eq!(
            top_texts,
            vec!["e0-r0", "e0-r1", "e0-r2", "e0-r3", "e0-r4", "e0-r5"]
        );
        assert_eq!(
            top_hits.hit_test(0, 0),
            Some(HitTarget::TranscriptToggleEntry(0))
        );

        let sep_before_250 = 250 * (lines_per_entry + 1) - 1;
        let mut mid_hits = HitMap::default();
        let mid = cache.collect_viewport(sep_before_250, 6, area, &mut mid_hits);
        let mid_texts: Vec<String> = mid.iter().map(line_text).collect();
        assert_eq!(
            mid_texts,
            vec!["", "e251-r0", "e251-r1", "e251-r2", "e251-r3", "e251-r4"]
        );
        assert_eq!(mid_hits.hit_test(0, 0), None);
        assert_eq!(
            mid_hits.hit_test(0, 1),
            Some(HitTarget::TranscriptToggleEntry(251))
        );

        let mut bot_hits = HitMap::default();
        let bot_start = cache.total_lines() - 6;
        let bot = cache.collect_viewport(bot_start, 6, area, &mut bot_hits);
        let bot_texts: Vec<String> = bot.iter().map(line_text).collect();
        assert_eq!(
            bot_texts,
            vec![
                "e499-r15", "e499-r16", "e499-r17", "e499-r18", "e499-r19", "e499-r20",
            ]
        );
        assert_eq!(
            bot_hits.hit_test(4, 5),
            Some(HitTarget::TranscriptShowAll(499))
        );
        assert_eq!(
            bot_hits.hit_test(0, 5),
            Some(HitTarget::TranscriptToggleEntry(499))
        );
    }

    #[test]
    fn tracked_entries_sync_rerenders_only_newly_pushed_entry() {
        let mut entries = TrackedEntries::from_vec(vec![TranscriptEntry::System("first".into())]);
        let config = TuiConfig::default();
        let theme = Theme::default();
        let style = TranscriptStyleView {
            width: 80,
            density: Density::Compact,
            prefixes: &config.chrome.prefixes,
            glyphs: &config.glyphs,
            theme: &theme,
            copy_buttons: true,
        };
        let now = Instant::now();

        let mut cache = TranscriptRenderCache::new();
        let overrides = ExpandOverrides::new();
        cache.sync(
            TranscriptCacheSync {
                tracked: &entries,
                slice_start: 0,
                entry_offset: 0,
                hidden_turns: 0,
                transcript_view: TranscriptViewMode::Normal,
                expand_overrides: &overrides,
                surface_copied_block: None,
                highlight_user_turn: None,
                rewind_file_counts: &[],
                style,
                running_glyph: "*",
                now,
            },
            |EntryRenderRequest { entry, .. }| RenderedCachedEntry {
                lines: vec![Line::raw(format!("{entry:?}"))],
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: false,
            },
            Vec::new,
            |_, _| Vec::new(),
        );
        assert_eq!(cache.render_count(), 1);

        entries.push(TranscriptEntry::System("second".into()));
        cache.reset_render_count();
        cache.sync(
            TranscriptCacheSync {
                tracked: &entries,
                slice_start: 0,
                entry_offset: 0,
                hidden_turns: 0,
                transcript_view: TranscriptViewMode::Normal,
                expand_overrides: &overrides,
                surface_copied_block: None,
                highlight_user_turn: None,
                rewind_file_counts: &[],
                style,
                running_glyph: "*",
                now,
            },
            |EntryRenderRequest { entry, .. }| RenderedCachedEntry {
                lines: vec![Line::raw(format!("{entry:?}"))],
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: false,
            },
            Vec::new,
            |_, _| Vec::new(),
        );
        assert_eq!(cache.render_count(), 1);
        assert_eq!(cache.total_lines(), 2);
    }

    #[test]
    fn focus_expanded_anchor_splits_header_and_body_hits_and_shifts_action_rows_with_offset() {
        let entries = TrackedEntries::from_vec(vec![
            TranscriptEntry::System("hidden-before-slice".into()),
            TranscriptEntry::System("also-hidden".into()),
            TranscriptEntry::Thinking("plan".into()),
            completed_tool_entry("t1", "read"),
        ]);
        let mut overrides = ExpandOverrides::new();
        // Anchor absolute index is entry_offset(5) + run_start(0) = 5.
        overrides.toggle_group(5);

        let mut cache = TranscriptRenderCache::new();
        sync_focus_cache(
            &mut cache,
            &entries,
            2,
            5,
            &overrides,
            |EntryRenderRequest { idx, .. }| RenderedCachedEntry {
                lines: vec![
                    Line::raw(format!("body-{idx}-r0")),
                    Line::raw(format!("body-{idx}-r1")),
                ],
                code_hits: vec![CachedCodeBlockHit {
                    row: 0,
                    col_offset: 10,
                    width: 6,
                    id: CodeBlockId {
                        surface: CodeBlockSurface::Transcript,
                        entry_idx: idx,
                        block_idx: 0,
                    },
                    code: "let x = 1;".into(),
                }],
                show_all_hit: Some(CachedActionHit {
                    row: 1,
                    col_offset: 2,
                    width: 8,
                }),
                toggleable: true,
            },
            |run, expanded| {
                let prefix = if expanded { "open" } else { "closed" };
                let len = run.len();
                vec![Line::raw(format!("{prefix}:{len}"))]
            },
        );

        let area = Rect::new(0, 0, 80, 10);
        let mut hits = HitMap::default();
        let viewport = cache.collect_viewport(0, 10, area, &mut hits);
        let texts: Vec<String> = viewport.iter().map(line_text).collect();
        assert_eq!(texts[0], "open:2");
        assert_eq!(texts[1], "├─ body-0-r0");
        assert_eq!(texts[2], "│  body-0-r1");
        assert_eq!(texts[3], "└─ body-1-r0");
        assert_eq!(texts[4], "   body-1-r1");
        assert_eq!(
            hits.hit_test(0, 0),
            Some(HitTarget::TranscriptToggleFocusGroup(5))
        );
        assert_eq!(hits.hit_test(0, 1), None);
        assert_eq!(
            hits.hit_test(3, 1),
            Some(HitTarget::TranscriptToggleEntry(5))
        );
        assert_eq!(hits.hit_test(14, 1), Some(HitTarget::CodeBlockCopy(0)));
        assert_eq!(hits.hit_test(6, 2), Some(HitTarget::TranscriptShowAll(5)));
        assert_eq!(hits.hit_test(0, 3), None);
        assert_eq!(
            hits.hit_test(3, 3),
            Some(HitTarget::TranscriptToggleEntry(6))
        );
    }

    #[test]
    fn focus_expanded_group_renders_unicode_and_ascii_tree_guides_and_spacing() {
        let entries = TrackedEntries::from_vec(vec![
            TranscriptEntry::System("before".into()),
            completed_tool_entry("t1", "read"),
            completed_tool_entry("t2", "grep"),
            TranscriptEntry::System("after".into()),
        ]);
        let mut overrides = ExpandOverrides::new();
        overrides.toggle_group(1);

        let ascii_table = load_builtin_tui_preset("ascii").expect("ascii preset");
        let ascii_config = resolve_tui_config(None, Some(&ascii_table), &toml::Table::new())
            .expect("resolve ascii");
        let unicode_config = TuiConfig::default();

        let cases = [
            (
                "unicode",
                &unicode_config,
                vec![
                    "w80:e0",
                    "",
                    "open:2",
                    "├─ w77:e1-r0",
                    "│  w77:e1-r1",
                    "└─ w77:e2-r0",
                    "   w77:e2-r1",
                    "",
                    "w80:e3",
                ],
            ),
            (
                "ascii",
                &ascii_config,
                vec![
                    "w80:e0",
                    "",
                    "open:2",
                    "|- w77:e1-r0",
                    "|  w77:e1-r1",
                    "`- w77:e2-r0",
                    "   w77:e2-r1",
                    "",
                    "w80:e3",
                ],
            ),
        ];

        for (label, config, expected) in cases {
            let mut cache = TranscriptRenderCache::new();
            sync_focus_cache_with_options(
                &mut cache,
                &entries,
                &overrides,
                FocusCacheSyncOptions {
                    slice_start: 0,
                    entry_offset: 0,
                    config,
                    width: 80,
                },
                |EntryRenderRequest { idx, width, .. }| {
                    let lines = if idx == 0 || idx == 3 {
                        vec![Line::raw(format!("w{width}:e{idx}"))]
                    } else {
                        vec![
                            Line::raw(format!("w{width}:e{idx}-r0")),
                            Line::raw(format!("w{width}:e{idx}-r1")),
                        ]
                    };
                    RenderedCachedEntry {
                        lines,
                        code_hits: Vec::new(),
                        show_all_hit: None,
                        toggleable: true,
                    }
                },
                |run, _| {
                    let len = run.len();
                    vec![Line::raw(format!("open:{len}"))]
                },
            );

            let area = Rect::new(0, 0, 80, 12);
            let mut hits = HitMap::default();
            let texts: Vec<String> = cache
                .collect_viewport(0, 12, area, &mut hits)
                .iter()
                .map(line_text)
                .collect();
            assert_eq!(texts, expected, "case `{label}`");
        }
    }

    #[test]
    fn focus_expanded_group_flips_last_branch_prefix_when_member_appends() {
        let mut entries = TrackedEntries::from_vec(vec![
            completed_tool_entry("t1", "read"),
            completed_tool_entry("t2", "grep"),
        ]);
        let mut overrides = ExpandOverrides::new();
        overrides.toggle_group(0);

        let mut cache = TranscriptRenderCache::new();
        let render_entry =
            |EntryRenderRequest { idx, .. }: EntryRenderRequest<'_>| RenderedCachedEntry {
                lines: vec![
                    Line::raw(format!("e{idx}-r0")),
                    Line::raw(format!("e{idx}-r1")),
                ],
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: true,
            };
        let render_summary = |run: &[TranscriptEntry], _: bool| {
            let len = run.len();
            vec![Line::raw(format!("open:{len}"))]
        };

        sync_focus_cache(
            &mut cache,
            &entries,
            0,
            0,
            &overrides,
            render_entry,
            render_summary,
        );
        let area = Rect::new(0, 0, 80, 12);
        let mut hits = HitMap::default();
        let before: Vec<String> = cache
            .collect_viewport(0, 12, area, &mut hits)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(
            before,
            vec!["open:2", "├─ e0-r0", "│  e0-r1", "└─ e1-r0", "   e1-r1"]
        );

        entries.push(completed_tool_entry("t3", "glob"));
        sync_focus_cache(
            &mut cache,
            &entries,
            0,
            0,
            &overrides,
            render_entry,
            render_summary,
        );
        let after: Vec<String> = cache
            .collect_viewport(0, 12, area, &mut hits)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(
            after,
            vec![
                "open:3",
                "├─ e0-r0",
                "│  e0-r1",
                "├─ e1-r0",
                "│  e1-r1",
                "└─ e2-r0",
                "   e2-r1",
            ]
        );
    }

    #[test]
    fn focus_expanded_group_skips_trailing_blank_thinking_for_last_branch_prefix() {
        let entries = TrackedEntries::from_vec(vec![
            completed_tool_entry("t1", "read"),
            completed_tool_entry("t2", "grep"),
            TranscriptEntry::Thinking("   \n ".into()),
        ]);
        let mut overrides = ExpandOverrides::new();
        overrides.toggle_group(0);

        let mut cache = TranscriptRenderCache::new();
        sync_focus_cache(
            &mut cache,
            &entries,
            0,
            0,
            &overrides,
            |EntryRenderRequest { idx, entry, .. }| {
                let lines = match entry {
                    TranscriptEntry::Thinking(t) if t.trim_end().is_empty() => Vec::new(),
                    _ => vec![Line::raw(format!("e{idx}"))],
                };
                RenderedCachedEntry {
                    lines,
                    code_hits: Vec::new(),
                    show_all_hit: None,
                    toggleable: true,
                }
            },
            |run, _| {
                let len = run.len();
                vec![Line::raw(format!("open:{len}"))]
            },
        );

        let area = Rect::new(0, 0, 80, 10);
        let mut hits = HitMap::default();
        let texts: Vec<String> = cache
            .collect_viewport(0, 10, area, &mut hits)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(texts, vec!["open:3", "├─ e0", "└─ e1"]);
    }

    #[test]
    fn focus_expanded_group_degrades_cleanly_at_narrow_widths() {
        let entries = TrackedEntries::from_vec(vec![
            completed_tool_entry("t1", "read"),
            completed_tool_entry("t2", "grep"),
        ]);
        let mut overrides = ExpandOverrides::new();
        overrides.toggle_group(0);

        let config = TuiConfig::default();
        let mut cache = TranscriptRenderCache::new();
        sync_focus_cache_with_options(
            &mut cache,
            &entries,
            &overrides,
            FocusCacheSyncOptions {
                slice_start: 0,
                entry_offset: 0,
                config: &config,
                width: 4,
            },
            |EntryRenderRequest { idx, width, .. }| RenderedCachedEntry {
                lines: vec![Line::raw(format!("w{width}:{idx}"))],
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: true,
            },
            |run, _| {
                let len = run.len();
                vec![Line::raw(format!("g{len}"))]
            },
        );

        let area = Rect::new(0, 0, 4, 6);
        let mut hits = HitMap::default();
        let texts: Vec<String> = cache
            .collect_viewport(0, 6, area, &mut hits)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(texts, vec!["g2", "w4:0", "w4:1"]);
        assert_eq!(
            hits.hit_test(0, 0),
            Some(HitTarget::TranscriptToggleFocusGroup(0))
        );
        assert_eq!(
            hits.hit_test(0, 1),
            Some(HitTarget::TranscriptToggleEntry(0))
        );
        assert_eq!(
            hits.hit_test(0, 2),
            Some(HitTarget::TranscriptToggleEntry(1))
        );
    }

    #[test]
    fn focus_cache_rebuilds_run_when_member_appends_or_running_tool_completes() {
        let mut entries = TrackedEntries::from_vec(vec![
            completed_tool_entry("t1", "read"),
            TranscriptEntry::ToolCall {
                id: "t2".into(),
                name: "grep".into(),
                arguments: "{}".into(),
                summary: None,
                status: ToolCallStatus::Running(None),
                display: None,
                started_at: Some(Instant::now()),
                duration: None,
            },
        ]);
        let overrides = ExpandOverrides::new();
        let mut cache = TranscriptRenderCache::new();
        let render_entry =
            |EntryRenderRequest { idx, .. }: EntryRenderRequest<'_>| RenderedCachedEntry {
                lines: vec![Line::raw(format!("entry-{idx}"))],
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: true,
            };
        let render_summary = |run: &[TranscriptEntry], _: bool| {
            let len = run.len();
            vec![Line::raw(format!("summary:{len}"))]
        };

        sync_focus_cache(
            &mut cache,
            &entries,
            0,
            0,
            &overrides,
            render_entry,
            render_summary,
        );
        let area = Rect::new(0, 0, 80, 10);
        let mut hits = HitMap::default();
        let before: Vec<String> = cache
            .collect_viewport(0, 10, area, &mut hits)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(before, vec!["summary:1", "", "entry-1"]);

        _ = entries.mutate_at(1, |entry| {
            if let TranscriptEntry::ToolCall { status, .. } = entry {
                *status = ToolCallStatus::Ok("ok".into());
            }
        });
        sync_focus_cache(
            &mut cache,
            &entries,
            0,
            0,
            &overrides,
            render_entry,
            render_summary,
        );
        let after_complete: Vec<String> = cache
            .collect_viewport(0, 10, area, &mut hits)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(after_complete, vec!["summary:2"]);

        entries.push(completed_tool_entry("t3", "glob"));
        sync_focus_cache(
            &mut cache,
            &entries,
            0,
            0,
            &overrides,
            render_entry,
            render_summary,
        );
        let after_append: Vec<String> = cache
            .collect_viewport(0, 10, area, &mut hits)
            .iter()
            .map(line_text)
            .collect();
        assert_eq!(after_append, vec!["summary:3"]);
    }

    #[test]
    fn transcript_render_cache_slices_past_u16_max_without_clamping() {
        let total = usize::from(u16::MAX) + 50;
        let entries = TrackedEntries::from_vec(vec![TranscriptEntry::System("synthetic".into())]);
        let mut cache = TranscriptRenderCache::new();
        sync_default_cache(&mut cache, &entries, Density::Normal, |_| {
            RenderedCachedEntry {
                lines: (0..total)
                    .map(|idx| Line::raw(format!("transcript-row-{idx}")))
                    .collect(),
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: false,
            }
        });

        let start = total - 5;
        assert!(start > usize::from(u16::MAX));

        let mut terminal = Terminal::new(TestBackend::new(40, 5)).expect("test terminal");
        let mut hits = HitMap::default();
        let area = Rect::new(0, 0, 40, 5);

        terminal
            .draw(|frame| {
                let visible = cache.collect_viewport(start, 5, area, &mut hits);
                frame.render_widget(Paragraph::new(visible), area);
            })
            .expect("draw transcript tail");

        let rendered = buffer_text(terminal.backend().buffer());
        let rows: Vec<&str> = rendered.lines().map(str::trim_end).collect();
        let expected: Vec<String> = (start..total)
            .map(|idx| format!("transcript-row-{idx}"))
            .collect();
        assert_eq!(rows, expected);
    }

    fn completed_tool_entry(id: &str, name: &str) -> TranscriptEntry {
        TranscriptEntry::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
            summary: None,
            status: ToolCallStatus::Ok("ok".into()),
            display: None,
            started_at: None,
            duration: None,
        }
    }

    #[derive(Clone, Copy)]
    struct FocusCacheSyncOptions<'a> {
        slice_start: usize,
        entry_offset: usize,
        config: &'a TuiConfig,
        width: u16,
    }

    fn sync_focus_cache<F, G>(
        cache: &mut TranscriptRenderCache,
        entries: &TrackedEntries,
        slice_start: usize,
        entry_offset: usize,
        overrides: &ExpandOverrides,
        render_entry: F,
        render_focus_summary: G,
    ) where
        F: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
        G: FnMut(&[TranscriptEntry], bool) -> Vec<Line<'static>>,
    {
        let config = TuiConfig::default();
        sync_focus_cache_with_options(
            cache,
            entries,
            overrides,
            FocusCacheSyncOptions {
                slice_start,
                entry_offset,
                config: &config,
                width: 80,
            },
            render_entry,
            render_focus_summary,
        );
    }

    fn sync_focus_cache_with_options<F, G>(
        cache: &mut TranscriptRenderCache,
        entries: &TrackedEntries,
        overrides: &ExpandOverrides,
        options: FocusCacheSyncOptions<'_>,
        render_entry: F,
        render_focus_summary: G,
    ) where
        F: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
        G: FnMut(&[TranscriptEntry], bool) -> Vec<Line<'static>>,
    {
        let theme = Theme::default();
        cache.sync(
            TranscriptCacheSync {
                tracked: entries,
                slice_start: options.slice_start,
                entry_offset: options.entry_offset,
                hidden_turns: 0,
                transcript_view: TranscriptViewMode::Focus,
                expand_overrides: overrides,
                surface_copied_block: None,
                highlight_user_turn: None,
                rewind_file_counts: &[],
                style: TranscriptStyleView {
                    width: options.width,
                    density: Density::Normal,
                    prefixes: &options.config.chrome.prefixes,
                    glyphs: &options.config.glyphs,
                    theme: &theme,
                    copy_buttons: true,
                },
                running_glyph: "*",
                now: Instant::now(),
            },
            render_entry,
            Vec::new,
            render_focus_summary,
        );
    }

    fn sync_default_cache<F>(
        cache: &mut TranscriptRenderCache,
        entries: &TrackedEntries,
        density: Density,
        render_entry: F,
    ) where
        F: FnMut(EntryRenderRequest<'_>) -> RenderedCachedEntry,
    {
        let config = TuiConfig::default();
        let theme = Theme::default();
        let overrides = ExpandOverrides::new();
        cache.sync(
            TranscriptCacheSync {
                tracked: entries,
                slice_start: 0,
                entry_offset: 0,
                hidden_turns: 0,
                transcript_view: TranscriptViewMode::Normal,
                expand_overrides: &overrides,
                surface_copied_block: None,
                highlight_user_turn: None,
                rewind_file_counts: &[],
                style: TranscriptStyleView {
                    width: 80,
                    density,
                    prefixes: &config.chrome.prefixes,
                    glyphs: &config.glyphs,
                    theme: &theme,
                    copy_buttons: true,
                },
                running_glyph: "*",
                now: Instant::now(),
            },
            render_entry,
            Vec::new,
            |_, _| Vec::new(),
        );
    }
}
