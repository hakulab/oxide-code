//! Transcript rendering and entry formatting.

mod entries;
mod notifications;

use std::borrow::Cow;
use std::cell::{RefCell, RefMut};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use ox_protocol::tui::TranscriptViewMode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use self::entries::render_transcript_entry;
pub(super) use self::entries::{build_user_message_lines, format_archive_pointer_hint};
pub(super) use self::notifications::{
    NotificationBatchTone, notification_batch_tone, notification_group_label, notification_label,
    push_background_notification_body,
};
use super::tool_call::{GutterCtx, fold_marker_prefix, format_duration, push_gutter_markdown_line};
use super::welcome::render_welcome;
use crate::app::{
    App, CodeBlockId, CodeBlockSurface, ExpandOverrides, RewindState, ScrollState, SessionTarget,
    ToolCallStatus, TrackedEntries, TranscriptEntry,
};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{
    MarkdownCache, MarkdownOptions, RenderedMarkdown, apply_copied_feedback,
    render_markdown_incremental_with_anchors,
};
use crate::render::transcript_cache::{
    CachedCodeBlockHit, RenderedCachedEntry, TranscriptCacheSync, TranscriptRenderCache,
    TranscriptStyleView,
};
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_owned_line};
use crate::style::config::{Density, TuiConfig};
use crate::style::theme::RenderCtx;

#[derive(Clone, Copy)]
struct TranscriptCtx<'a> {
    render: RenderCtx<'a>,
    config: &'a TuiConfig,
    running_glyph: &'a str,
    ascii: bool,
    copy_label: Option<&'a str>,
    copied_label: Option<&'a str>,
    surface: CodeBlockSurface,
    copied_block: Option<CodeBlockId>,
    now: Instant,
    show_expand_hint: bool,
}

#[derive(Clone, Copy)]
struct GutterMarkdownTarget<'a> {
    gutter_ctx: &'a GutterCtx<'a>,
    entry_idx: usize,
    block_idx_offset: usize,
}

impl TranscriptCtx<'_> {
    fn render_markdown(
        self,
        text: &str,
        width: Option<u16>,
        entry_idx: usize,
        block_idx_offset: usize,
        cache: &mut MarkdownCache,
    ) -> RenderedMarkdown {
        let md_opts = MarkdownOptions::new(self.render.theme)
            .width(width)
            .ascii(self.ascii)
            .copy_label(self.copy_label);
        let mut rendered = render_markdown_incremental_with_anchors(cache, text, &md_opts);
        if let Some(copied) = self.copied_block
            && copied.surface == self.surface
            && copied.entry_idx == entry_idx
            && let Some(local_block_idx) = copied.block_idx.checked_sub(block_idx_offset)
            && let Some(label) = self.copied_label
        {
            apply_copied_feedback(
                &mut rendered,
                local_block_idx,
                label,
                self.render.theme.tool.ok,
            );
        }
        rendered
    }

    /// Renders `text` as markdown wrapped to `target.gutter_ctx.body_width`, appends
    /// gutter-prefixed lines to `out`, records copy-button hits shifted by
    /// `target.block_idx_offset`, and returns the count of rendered code blocks.
    fn push_gutter_markdown(
        self,
        out: &mut Vec<Line<'static>>,
        text: &str,
        cache: &mut MarkdownCache,
        code_hits: &mut Vec<CachedCodeBlockHit>,
        target: GutterMarkdownTarget<'_>,
    ) -> usize {
        let body_width = u16::try_from(target.gutter_ctx.body_width).unwrap_or(u16::MAX);
        let rendered = self.render_markdown(
            text,
            (body_width > 0).then_some(body_width),
            target.entry_idx,
            target.block_idx_offset,
            cache,
        );
        let block_count = rendered
            .copy_anchors
            .iter()
            .map(|anchor| anchor.block_idx + 1)
            .max()
            .unwrap_or(0);
        let gutter_w = target.gutter_ctx.gutter.content.width();
        let mut anchor_idx = 0usize;
        for (idx, line) in rendered.lines.into_iter().enumerate() {
            let row = out.len();
            while let Some(anchor) = rendered.copy_anchors.get(anchor_idx) {
                if anchor.line_idx != idx {
                    break;
                }
                code_hits.push(CachedCodeBlockHit {
                    row,
                    col_offset: gutter_w + anchor.col_offset,
                    width: anchor.width,
                    id: CodeBlockId {
                        surface: self.surface,
                        entry_idx: target.entry_idx,
                        block_idx: target.block_idx_offset + anchor.block_idx,
                    },
                    code: anchor.code.clone(),
                });
                anchor_idx += 1;
            }
            push_gutter_markdown_line(out, line, target.gutter_ctx);
        }
        block_count
    }
}

#[derive(Clone)]
pub(super) struct EntriesView<'a> {
    pub(super) tracked: &'a TrackedEntries,
    pub(super) slice_start: usize,
    pub(super) entry_offset: usize,
    pub(super) hidden_turns: usize,
    pub(super) scroll: &'a ScrollState,
    pub(super) transcript_view: TranscriptViewMode,
    pub(super) expand_overrides: &'a ExpandOverrides,
    pub(super) markdown_caches: &'a RefCell<Vec<MarkdownCache>>,
    pub(super) render_cache: &'a RefCell<TranscriptRenderCache>,
    pub(super) spinner_tick: usize,
    pub(super) surface: CodeBlockSurface,
    pub(super) copied_block: Option<CodeBlockId>,
    pub(super) pane_target: Option<HitTarget>,
    pub(super) jump_pill_target: Option<HitTarget>,
    pub(super) pause_auto_follow: bool,
    pub(super) now: Instant,
}

#[derive(Clone, Copy)]
struct CachedSurfaceSpec<'a> {
    tracked: &'a TrackedEntries,
    slice_start: usize,
    entry_offset: usize,
    hidden_turns: usize,
    transcript_view: TranscriptViewMode,
    expand_overrides: &'a ExpandOverrides,
    markdown_caches: &'a RefCell<Vec<MarkdownCache>>,
    render_cache: &'a RefCell<TranscriptRenderCache>,
    spinner_tick: usize,
    surface: CodeBlockSurface,
    copied_block: Option<CodeBlockId>,
    copy_buttons: bool,
    highlight_user_turn: Option<usize>,
    rewind_file_counts: &'a [usize],
    now: Instant,
}

pub(super) fn render_transcript(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> bool {
    if *app.focused_target() == SessionTarget::Root
        && app.entries().is_empty()
        && app.hidden_turns() == 0
        && config.show_welcome
    {
        render_welcome(app, ctx, config, frame, area, hits);
        return false;
    }
    let slice_start = app
        .entries()
        .len()
        .saturating_sub(app.visible_entries().len());
    let show_jump_pill =
        !app.is_selecting_text() && app.overlay().is_none() && app.active_trigger().is_none();
    let scrolled_up = render_entries(
        EntriesView {
            tracked: app.tracked_entries(),
            slice_start,
            entry_offset: slice_start,
            hidden_turns: app.hidden_turns(),
            scroll: app.scroll_state(),
            transcript_view: app.transcript_view(),
            expand_overrides: app.expand_overrides(),
            markdown_caches: app.markdown_caches(),
            render_cache: app.transcript_render_cache(),
            spinner_tick: app.spinner_tick(),
            surface: CodeBlockSurface::Transcript,
            copied_block: app.copied_code_block(),
            pane_target: Some(HitTarget::TranscriptPane),
            jump_pill_target: None,
            pause_auto_follow: app.is_selecting_text(),
            now: app.task_clock_now(),
        },
        ctx,
        config,
        frame,
        area,
        hits,
    );
    show_jump_pill && scrolled_up
}

pub(super) fn render_entries(
    view: EntriesView<'_>,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> bool {
    if let Some(target) = view.pane_target {
        hits.push(area, target);
    }
    hits.push_selectable(area);
    view.scroll.set_viewport_height(area.height);

    let inner_height = usize::from(area.height);
    let render_cache = sync_transcript_cache(
        CachedSurfaceSpec {
            tracked: view.tracked,
            slice_start: view.slice_start,
            entry_offset: view.entry_offset,
            hidden_turns: view.hidden_turns,
            transcript_view: view.transcript_view,
            expand_overrides: view.expand_overrides,
            markdown_caches: view.markdown_caches,
            render_cache: view.render_cache,
            spinner_tick: view.spinner_tick,
            surface: view.surface,
            copied_block: view
                .copied_block
                .filter(|copied| copied.surface == view.surface),
            copy_buttons: true,
            highlight_user_turn: None,
            rewind_file_counts: &[],
            now: view.now,
        },
        ctx,
        config,
        area.width,
    );

    let max_scroll = render_cache.total_lines().saturating_sub(inner_height);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let clamped_scroll = view
        .scroll
        .resolve_offset(max_scroll_u16, view.pause_auto_follow);
    let start = max_scroll.saturating_sub(usize::from(clamped_scroll));

    let visible = render_cache.collect_viewport(start, inner_height, area, hits);
    frame.render_widget(Paragraph::new(visible), area);

    let scrolled_up = clamped_scroll > 0;
    if let Some(pill_target) = view.jump_pill_target
        && scrolled_up
    {
        let ascii = config.glyphs.is_ascii();
        let (label, style) = build_jump_to_bottom_pill(view.scroll, ctx, ascii);
        render_jump_to_bottom_pill_overlay(&label, style, pill_target, ascii, frame, area, hits);
    }
    scrolled_up
}

pub(super) fn build_jump_to_bottom_pill(
    scroll: &ScrollState,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> (String, Style) {
    let arrow = if ascii { 'v' } else { '↓' };
    let unread_entries = scroll.unread_entries();
    if unread_entries > 0 {
        let noun = crate::pluralize(unread_entries, "message", "messages");
        (
            format!(" {arrow} {unread_entries} new {noun} "),
            ctx.theme
                .overlay
                .title
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        )
    } else if scroll.has_unread_stream() {
        (
            format!(" {arrow} New output "),
            ctx.theme
                .overlay
                .title
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        )
    } else {
        (
            format!(" {arrow} Back to bottom "),
            ctx.theme.chrome.muted.add_modifier(Modifier::REVERSED),
        )
    }
}

pub(super) fn render_jump_to_bottom_pill_overlay(
    label: &str,
    style: Style,
    target: HitTarget,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.height < 2 || area.width < 8 {
        return;
    }
    let max_pill_w = usize::from(area.width.saturating_sub(1)).max(1);
    let fitted = truncate_to_width(label, max_pill_w, ascii);
    let pill_w = u16::try_from(fitted.width())
        .unwrap_or(area.width)
        .min(area.width);
    let right_pad = u16::from(area.width > pill_w);
    let pill_x = area
        .x
        .saturating_add(area.width.saturating_sub(pill_w + right_pad));
    let pill_y = area.y.saturating_add(area.height.saturating_sub(1));
    let pill_rect = Rect::new(pill_x, pill_y, pill_w, 1);

    frame.render_widget(Clear, pill_rect);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(fitted, style))),
        pill_rect,
    );
    hits.push(pill_rect, target);
}

pub(super) fn render_rewind_transcript(
    app: &App,
    state: &RewindState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push_selectable(area);
    app.set_viewport_height(area.height);
    let inner_height = usize::from(area.height);
    let render_cache = sync_transcript_cache(
        CachedSurfaceSpec {
            tracked: app.tracked_entries(),
            slice_start: 0,
            entry_offset: 0,
            hidden_turns: 0,
            transcript_view: state.expand.view(),
            expand_overrides: state.expand.overrides(),
            markdown_caches: app.markdown_caches(),
            render_cache: app.transcript_render_cache(),
            spinner_tick: app.spinner_tick(),
            surface: CodeBlockSurface::Transcript,
            copied_block: None,
            copy_buttons: false,
            highlight_user_turn: Some(state.selected_turn),
            rewind_file_counts: state.per_turn_file_counts(),
            now: app.task_clock_now(),
        },
        ctx,
        config,
        area.width,
    );

    let max_scroll = render_cache.total_lines().saturating_sub(inner_height);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);

    if state.needs_scroll_to_selected.get() {
        if let Some(target_y) = render_cache.selected_wrapped_start() {
            let desired_start = target_y.saturating_sub(2).min(max_scroll);
            let desired_scroll = max_scroll.saturating_sub(desired_start);
            state
                .scroll
                .set(u16::try_from(desired_scroll).unwrap_or(u16::MAX));
        }
        state.needs_scroll_to_selected.set(false);
    }

    let clamped_scroll = state.scroll.get().min(max_scroll_u16);
    state.scroll.set(clamped_scroll);
    let start = max_scroll.saturating_sub(usize::from(clamped_scroll));

    let visible = render_cache.collect_viewport(start, inner_height, area, hits);
    frame.render_widget(Paragraph::new(visible), area);
}

fn sync_transcript_cache<'a>(
    spec: CachedSurfaceSpec<'a>,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    width: u16,
) -> RefMut<'a, TranscriptRenderCache> {
    let copy_label = spec.copy_buttons.then(|| config.glyphs.code_copy_label());
    let copied_label = spec.copy_buttons.then(|| config.glyphs.code_copied_label());
    let running_glyph = config.glyphs.tool_running_frame(spec.spinner_tick);
    let base_ctx = TranscriptCtx {
        render: RenderCtx {
            width,
            expanded: spec.transcript_view == TranscriptViewMode::Expanded,
            ..ctx
        },
        config,
        running_glyph,
        ascii: config.glyphs.is_ascii(),
        copy_label: copy_label.as_deref(),
        copied_label: copied_label.as_deref(),
        surface: spec.surface,
        copied_block: spec.copied_block,
        now: spec.now,
        show_expand_hint: true,
    };
    let style = TranscriptStyleView {
        width,
        density: config.chrome.density,
        prefixes: &config.chrome.prefixes,
        glyphs: &config.glyphs,
        theme: ctx.theme,
        copy_buttons: spec.copy_buttons,
    };

    let visible_len = spec.tracked.len().saturating_sub(spec.slice_start);
    let mut md_caches = spec.markdown_caches.borrow_mut();
    if visible_len == 0 && spec.hidden_turns == 0 {
        md_caches.clear();
    } else {
        md_caches.resize_with(visible_len, MarkdownCache::new);
    }

    let mut render_cache = spec.render_cache.borrow_mut();
    render_cache.sync(
        TranscriptCacheSync {
            tracked: spec.tracked,
            slice_start: spec.slice_start,
            entry_offset: spec.entry_offset,
            hidden_turns: spec.hidden_turns,
            transcript_view: spec.transcript_view,
            expand_overrides: spec.expand_overrides,
            surface_copied_block: spec.copied_block,
            highlight_user_turn: spec.highlight_user_turn,
            rewind_file_counts: spec.rewind_file_counts,
            style,
            running_glyph,
            now: spec.now,
        },
        |idx, entry, expanded, selected, rewind_file_count| {
            render_entry_for_cache(
                entry,
                spec.entry_offset + idx,
                expanded,
                selected,
                rewind_file_count,
                &mut md_caches[idx],
                base_ctx,
            )
        },
        || build_preamble_lines(visible_len == 0, spec.hidden_turns, base_ctx),
        |run, expanded| build_focus_summary_lines(run, expanded, base_ctx),
    );
    render_cache
}

fn render_entry_for_cache(
    entry: &TranscriptEntry,
    abs_idx: usize,
    expanded: bool,
    selected: bool,
    rewind_file_count: usize,
    cache: &mut MarkdownCache,
    base_ctx: TranscriptCtx<'_>,
) -> RenderedCachedEntry {
    let entry_ctx = TranscriptCtx {
        render: RenderCtx {
            expanded,
            ..base_ctx.render
        },
        ..base_ctx
    };
    let mut lines = Vec::new();
    let mut code_hits = Vec::new();
    let (toggleable, show_all_hit) = render_transcript_entry(
        &mut lines,
        &mut code_hits,
        entry,
        abs_idx,
        selected,
        cache,
        entry_ctx,
    );
    if rewind_file_count > 0
        && let Some(mut tail_line) = lines.pop()
    {
        let file_word = crate::pluralize(rewind_file_count, "file", "files");
        let badge_style = if selected {
            base_ctx.render.theme.overlay.selected
        } else {
            base_ctx.render.theme.chrome.muted
        };
        tail_line.spans.push(Span::styled(
            format!(" [{rewind_file_count} {file_word}]"),
            badge_style,
        ));
        let options = WrapOptions::new(usize::from(base_ctx.render.width)).hanging_indent(true);
        lines.extend(wrap_owned_line(tail_line, &options));
    }
    RenderedCachedEntry {
        lines,
        code_hits,
        show_all_hit,
        toggleable,
    }
}

fn build_preamble_lines(
    entries_empty: bool,
    hidden_turns: usize,
    ctx: TranscriptCtx<'_>,
) -> Vec<Line<'static>> {
    let mut raw_lines = Vec::new();
    if entries_empty && hidden_turns == 0 {
        let prompt = empty_transcript_prompt(ctx.config.input.triggers.command);
        raw_lines.push(Line::from(Span::styled(
            prompt,
            ctx.render.theme.chrome.muted,
        )));
    } else {
        push_hidden_turns_banner(&mut raw_lines, hidden_turns, !entries_empty, ctx);
    }
    let options = WrapOptions::new(usize::from(ctx.render.width)).hanging_indent(true);
    let mut wrapped = Vec::with_capacity(raw_lines.len());
    for line in raw_lines {
        wrapped.extend(wrap_owned_line(line, &options));
    }
    wrapped
}

pub(super) fn empty_transcript_prompt(command_prefix: char) -> String {
    format!("Type a prompt below and press Enter to begin ({command_prefix}help for commands).")
}

fn push_hidden_turns_banner(
    lines: &mut Vec<Line<'static>>,
    hidden_turns: usize,
    has_entries: bool,
    ctx: TranscriptCtx<'_>,
) {
    if hidden_turns == 0 {
        return;
    }
    let bar = if ctx.ascii { "--" } else { "──" };
    let turn_word = crate::pluralize(hidden_turns, "turn", "turns");
    let label = format!("{bar} {hidden_turns} earlier {turn_word} hidden {bar}");
    lines.push(Line::from(Span::styled(
        label,
        ctx.render.theme.chrome.muted,
    )));
    if has_entries {
        lines.push(Line::default());
    }
}

fn build_focus_summary_lines(
    run: &[TranscriptEntry],
    expanded: bool,
    ctx: TranscriptCtx<'_>,
) -> Vec<Line<'static>> {
    const MAX_BREAKDOWN_CATEGORIES: usize = 4;

    let chevron = if expanded {
        ctx.config.glyphs.tool_expanded.trim()
    } else {
        ctx.config.glyphs.tool_collapsed.trim()
    };
    let chevron = if chevron.is_empty() {
        match (ctx.ascii, expanded) {
            (true, false) => ">",
            (true, true) => "v",
            (false, false) => "▸",
            (false, true) => "▾",
        }
    } else {
        chevron
    };
    let sep = if ctx.ascii { " | " } else { " · " };
    let times = if ctx.ascii { "x" } else { "×" };

    let mut tool_count = 0usize;
    let mut thinking_count = 0usize;
    let mut categories: BTreeMap<Cow<'_, str>, usize> = BTreeMap::new();
    let mut total_duration = Duration::ZERO;

    for entry in run {
        match entry {
            TranscriptEntry::Thinking(_) => thinking_count += 1,
            TranscriptEntry::ToolCall { name, duration, .. } => {
                tool_count += 1;
                let clean_name = crate::sanitize_body_line(name);
                let category = if clean_name.starts_with("mcp__") {
                    Cow::Borrowed("MCP")
                } else {
                    clean_name
                };
                *categories.entry(category).or_insert(0) += 1;
                if let Some(dur) = duration {
                    total_duration += *dur;
                }
            }
            _ => {}
        }
    }

    let muted = ctx.render.theme.chrome.muted;
    let line = if tool_count > 0 {
        let mut ranked: Vec<(Cow<'_, str>, usize)> = categories.into_iter().collect();
        ranked.sort_by(|(name_a, count_a), (name_b, count_b)| {
            Reverse(*count_a)
                .cmp(&Reverse(*count_b))
                .then_with(|| name_a.cmp(name_b))
        });
        let mut breakdown_parts: Vec<String> = ranked
            .iter()
            .take(MAX_BREAKDOWN_CATEGORIES)
            .map(|(name, count)| {
                if *count > 1 {
                    format!("{name} {times}{count}")
                } else {
                    name.as_ref().to_owned()
                }
            })
            .collect();
        if ranked.len() > MAX_BREAKDOWN_CATEGORIES {
            let rem = ranked.len() - MAX_BREAKDOWN_CATEGORIES;
            breakdown_parts.push(format!("+{rem} more"));
        }
        let breakdown = breakdown_parts.join(", ");
        let noun = crate::pluralize(tool_count, "call", "calls");
        let mut parts = vec![format!("{tool_count} tool {noun} ({breakdown})")];
        if thinking_count > 0 {
            parts.push(format!("{thinking_count} thinking"));
        }
        if !total_duration.is_zero()
            && let Some(dur) = format_duration(total_duration)
        {
            parts.push(dur);
        }

        let mut spans = vec![Span::styled(fold_marker_prefix(chevron), muted)];
        let tool_ok = ctx.config.glyphs.tool_ok.trim();
        if !tool_ok.is_empty() {
            spans.push(Span::styled(
                format!("{tool_ok} "),
                ctx.render.theme.tool.ok,
            ));
        }
        spans.push(Span::styled(parts.join(sep), muted));
        Line::from(spans)
    } else {
        let noun = crate::pluralize(thinking_count, "block", "blocks");
        let prefix = fold_marker_prefix(chevron);
        Line::from(Span::styled(
            format!("{prefix}{thinking_count} thinking {noun}"),
            muted,
        ))
    };

    wrap_owned_line(
        line,
        &WrapOptions::new(usize::from(ctx.render.width)).hanging_indent(true),
    )
}

pub(crate) const fn is_focus_collapsible(entry: &TranscriptEntry) -> bool {
    matches!(
        entry,
        TranscriptEntry::Thinking(_)
            | TranscriptEntry::ToolCall {
                status: ToolCallStatus::Ok(_),
                ..
            }
    )
}

pub(super) fn render_preview_entries(
    entries: &[TranscriptEntry],
    render: RenderCtx<'_>,
    config: &TuiConfig,
    inner_width: u16,
    now: Instant,
) -> Vec<Line<'static>> {
    if entries.is_empty() {
        return Vec::new();
    }
    let ctx = TranscriptCtx {
        render: RenderCtx {
            width: inner_width,
            expanded: false,
            ..render
        },
        config,
        running_glyph: config.glyphs.tool_running_frame(0),
        ascii: config.glyphs.is_ascii(),
        copy_label: None,
        copied_label: None,
        surface: CodeBlockSurface::Transcript,
        copied_block: None,
        now,
        show_expand_hint: false,
    };
    let mut lines = Vec::new();
    let mut code_hits = Vec::new();
    let mut cache = MarkdownCache::new();
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            push_entry_separator(&mut lines, ctx);
        }
        cache.clear();
        _ = render_transcript_entry(
            &mut lines,
            &mut code_hits,
            entry,
            idx,
            false,
            &mut cache,
            ctx,
        );
    }
    lines
}

fn push_entry_separator(lines: &mut Vec<Line<'static>>, ctx: TranscriptCtx<'_>) {
    match ctx.config.chrome.density {
        Density::Compact => {}
        Density::Normal => lines.push(Line::default()),
    }
}

#[cfg(test)]
mod tests;
