//! Per-entry wrapped line cache and O(log N + viewport) assembly for transcript surfaces.

use std::time::Instant;

use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::app::{CodeBlockId, ExpandOverrides, ToolCallStatus, TrackedEntries, TranscriptEntry};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::ui::tool_call::format_duration;
use crate::style::config::{Density, TuiGlyphsConfig, TuiPrefixesConfig};
use crate::style::theme::Theme;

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

#[derive(Debug, Clone)]
struct CachedEntry {
    rev: u64,
    expanded: bool,
    selected: bool,
    rewind_file_count: usize,
    copied_block_idx: Option<usize>,
    running_snapshot: Option<(String, Option<String>)>,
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
    pub(crate) default_expanded: bool,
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
    default_expanded: bool,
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
        self.default_expanded = false;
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

    pub(crate) fn sync<FEntry, FPreamble>(
        &mut self,
        sync: TranscriptCacheSync<'_>,
        mut render_entry: FEntry,
        render_preamble: FPreamble,
    ) where
        FEntry: FnMut(usize, &TranscriptEntry, bool, bool, usize) -> RenderedCachedEntry,
        FPreamble: FnOnce() -> Vec<Line<'static>>,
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

        let all_clean = !style_changed
            && !offset_changed
            && self.hidden_turns == sync.hidden_turns
            && self.was_empty == entries.is_empty()
            && self.entries.len() == entries.len()
            && self.collection_rev == collection_rev
            && self.expand_rev == expand_rev
            && self.default_expanded == sync.default_expanded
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

        if style_changed || offset_changed {
            self.entries.clear();
            self.offsets.clear();
            if style_changed {
                self.style = Some(sync.style.to_owned());
            }
            self.entry_offset = sync.entry_offset;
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

        let first_entry_dirty = self.sync_entries(entries, entry_revs, sync, &mut render_entry);
        first_dirty_offset = first_dirty_offset.min(first_entry_dirty);

        self.collection_rev = collection_rev;
        self.expand_rev = expand_rev;
        self.default_expanded = sync.default_expanded;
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

            if entry.toggleable {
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
        FEntry: FnMut(usize, &TranscriptEntry, bool, bool, usize) -> RenderedCachedEntry,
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
                let rendered = render_entry(
                    idx,
                    entry,
                    cached.expanded,
                    cached.selected,
                    cached.rewind_file_count,
                );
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

    fn sync_entries<FEntry>(
        &mut self,
        entries: &[TranscriptEntry],
        entry_revs: &[u64],
        sync: TranscriptCacheSync<'_>,
        render_entry: &mut FEntry,
    ) -> usize
    where
        FEntry: FnMut(usize, &TranscriptEntry, bool, bool, usize) -> RenderedCachedEntry,
    {
        self.running_indices.clear();
        self.entry_turn_indices.clear();
        self.entry_turn_indices.reserve(entries.len());
        self.selected_entry_idx = None;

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

            let entry_default_expanded =
                sync.default_expanded || matches!(entry, TranscriptEntry::Recap { .. });
            let expanded = sync
                .expand_overrides
                .is_expanded(entry_default_expanded, abs_idx);
            let copied_block_idx = sync
                .surface_copied_block
                .and_then(|copied| (copied.entry_idx == abs_idx).then_some(copied.block_idx));
            let running_snapshot = running_tool_snapshot(entry, sync.running_glyph, sync.now);
            if running_snapshot.is_some() {
                self.running_indices.push(idx);
            }

            let entry_rev = entry_revs[idx];
            let is_hit = self.entries.get(idx).is_some_and(|cached| {
                cached.rev == entry_rev
                    && cached.expanded == expanded
                    && cached.selected == selected
                    && cached.rewind_file_count == rewind_file_count
                    && cached.copied_block_idx == copied_block_idx
                    && cached.running_snapshot == running_snapshot
            });
            if is_hit {
                continue;
            }

            let rendered = render_entry(idx, entry, expanded, selected, rewind_file_count);
            let next_cached = CachedEntry {
                rev: entry_rev,
                expanded,
                selected,
                rewind_file_count,
                copied_block_idx,
                running_snapshot,
                lines: rendered.lines,
                code_hits: rendered.code_hits,
                show_all_hit: rendered.show_all_hit,
                toggleable: rendered.toggleable,
            };
            if idx < self.entries.len() {
                self.entries[idx] = next_cached;
            } else {
                self.entries.push(next_cached);
            }
            #[cfg(test)]
            {
                self.render_count += 1;
            }
            first_dirty_offset = first_dirty_offset.min(idx);
        }
        first_dirty_offset
    }

    fn rebuild_offsets_from(&mut self, start_idx: usize, density: Density) {
        self.offsets.truncate(start_idx);
        let mut cursor = if start_idx == 0 {
            self.preamble.len()
        } else {
            self.offsets[start_idx - 1].end
        };

        for idx in start_idx..self.entries.len() {
            if idx > 0 && density == Density::Normal {
                cursor = cursor.saturating_add(1);
            }
            let start = cursor;
            let end = start.saturating_add(self.entries[idx].lines.len());
            self.offsets.push(EntrySpan { start, end });
            cursor = end;
        }
        self.total_lines = cursor;
    }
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

    use ratatui::layout::Rect;
    use ratatui::text::Line;

    use super::{
        CachedActionHit, RenderedCachedEntry, TranscriptCacheSync, TranscriptRenderCache,
        TranscriptStyleView,
    };
    use crate::app::{ExpandOverrides, TrackedEntries, TranscriptEntry};
    use crate::render::hit_map::{HitMap, HitTarget};
    use crate::style::config::{Density, TuiConfig};
    use crate::style::theme::Theme;
    use crate::test_support::line_text;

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
        sync_default_cache(&mut cache, &entries, Density::Normal, |idx, _, _, _, _| {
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

        let expected_total = (entry_count - 1) * lines_per_entry + (entry_count - 1);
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
            vec!["", "", "e251-r0", "e251-r1", "e251-r2", "e251-r3"]
        );
        assert_eq!(mid_hits.hit_test(0, 0), None);
        assert_eq!(mid_hits.hit_test(0, 1), None);
        assert_eq!(
            mid_hits.hit_test(0, 2),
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
                default_expanded: false,
                expand_overrides: &overrides,
                surface_copied_block: None,
                highlight_user_turn: None,
                rewind_file_counts: &[],
                style,
                running_glyph: "*",
                now,
            },
            |_, entry, _, _, _| RenderedCachedEntry {
                lines: vec![Line::raw(format!("{entry:?}"))],
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: false,
            },
            Vec::new,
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
                default_expanded: false,
                expand_overrides: &overrides,
                surface_copied_block: None,
                highlight_user_turn: None,
                rewind_file_counts: &[],
                style,
                running_glyph: "*",
                now,
            },
            |_, entry, _, _, _| RenderedCachedEntry {
                lines: vec![Line::raw(format!("{entry:?}"))],
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: false,
            },
            Vec::new,
        );
        assert_eq!(cache.render_count(), 1);
        assert_eq!(cache.total_lines(), 2);
    }

    fn sync_default_cache<F>(
        cache: &mut TranscriptRenderCache,
        entries: &TrackedEntries,
        density: Density,
        render_entry: F,
    ) where
        F: FnMut(usize, &TranscriptEntry, bool, bool, usize) -> RenderedCachedEntry,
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
                default_expanded: false,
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
        );
    }
}
