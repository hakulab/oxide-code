//! Transcript rendering and entry formatting.

use std::borrow::Cow;
use std::cell::RefCell;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::disclosure::{
    BoundedBodySpec, INLINE_HEAD_LINES, INLINE_MAX_BODY_LINES, INLINE_TAIL_LINES,
    RenderedActionHit, bound_inline_body_lines,
};
use crate::app::{
    App, CodeBlockId, CodeBlockSurface, ExpandOverrides, RewindState, ScrollState, TranscriptEntry,
};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{
    CodeBlockCopyAnchor, MarkdownCache, MarkdownOptions, RenderedMarkdown, apply_copied_feedback,
    render_inline_markdown, render_markdown_incremental_with_anchors,
};
use crate::render::transcript_cache::{
    CachedActionHit, CachedCodeBlockHit, RenderedCachedEntry, TranscriptCacheSync,
    TranscriptRenderCache, TranscriptStyleKey,
};
use crate::render::wrapping::{WrapOptions, truncate_spans_to_width, wrap_line, wrap_owned_line};
use crate::style::config::{Density, MessagePrefix, TuiConfig};
use crate::style::theme::RenderCtx;

const SHELL_COLLAPSED_LINES: usize = 3;
const THINKING_PREVIEW_MAX_COLS: usize = 60;

#[derive(Clone, Copy)]
struct TranscriptCtx<'a> {
    render: RenderCtx<'a>,
    config: &'a TuiConfig,
    running_glyph: &'a str,
    inner_width: u16,
    ascii: bool,
    copy_label: Option<&'a str>,
    copied_label: Option<&'a str>,
    surface: CodeBlockSurface,
    copied_block: Option<CodeBlockId>,
    now: Instant,
    show_expand_hint: bool,
}

pub(super) struct RawCodeBlockHit {
    pub(super) raw_line: usize,
    pub(super) col_offset: usize,
    pub(super) width: usize,
    pub(super) id: CodeBlockId,
    pub(super) code: String,
}

#[derive(Clone, Copy)]
pub(super) struct EntriesView<'a> {
    pub(super) entries: &'a [TranscriptEntry],
    pub(super) entry_revs: &'a [u64],
    pub(super) collection_rev: u64,
    pub(super) entry_offset: usize,
    pub(super) hidden_turns: usize,
    pub(super) scroll: &'a ScrollState,
    pub(super) expand_overrides: &'a ExpandOverrides,
    pub(super) expand_rev: u64,
    pub(super) markdown_caches: &'a RefCell<Vec<MarkdownCache>>,
    pub(super) render_cache: &'a RefCell<TranscriptRenderCache>,
    pub(super) spinner_tick: usize,
    pub(super) surface: CodeBlockSurface,
    pub(super) copied_block: Option<CodeBlockId>,
    pub(super) pane_target: Option<HitTarget>,
    pub(super) now: Instant,
}

pub(super) fn render_entries(
    view: EntriesView<'_>,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if let Some(target) = view.pane_target {
        hits.push(area, target);
    }
    view.scroll.set_viewport_height(area.height);

    let inner_height = usize::from(area.height);
    let copy_label = config.glyphs.code_copy_label();
    let copied_label = config.glyphs.code_copied_label();
    let running_glyph = config.glyphs.tool_running_frame(view.spinner_tick);
    let surface_copied_block = view
        .copied_block
        .filter(|copied| copied.surface == view.surface);
    let base_ctx = TranscriptCtx {
        render: RenderCtx {
            width: area.width,
            ..ctx
        },
        config,
        running_glyph,
        inner_width: area.width,
        ascii: config.glyphs.is_ascii(),
        copy_label: Some(copy_label.as_ref()),
        copied_label: Some(copied_label.as_ref()),
        surface: view.surface,
        copied_block: surface_copied_block,
        now: view.now,
        show_expand_hint: true,
    };
    let style = TranscriptStyleKey {
        width: area.width,
        density: config.chrome.density,
        prefixes: config.chrome.prefixes.clone(),
        glyphs: config.glyphs.clone(),
        theme: ctx.theme.clone(),
        copy_buttons: true,
        show_expand_hint: true,
    };

    let mut md_caches = view.markdown_caches.borrow_mut();
    if view.entries.is_empty() && view.hidden_turns == 0 {
        md_caches.clear();
    } else {
        md_caches.resize_with(view.entries.len(), MarkdownCache::new);
    }

    let mut render_cache = view.render_cache.borrow_mut();
    render_cache.sync(
        TranscriptCacheSync {
            entries: view.entries,
            entry_revs: view.entry_revs,
            collection_rev: view.collection_rev,
            entry_offset: view.entry_offset,
            hidden_turns: view.hidden_turns,
            default_expanded: ctx.expanded,
            expand_overrides: view.expand_overrides,
            expand_rev: view.expand_rev,
            surface_copied_block,
            highlight_user_turn: None,
            rewind_file_counts: &[],
            style: &style,
            running_glyph,
            now: view.now,
        },
        |idx, entry, expanded, selected, rewind_file_count| {
            render_entry_for_cache(
                entry,
                view.entry_offset + idx,
                expanded,
                selected,
                rewind_file_count,
                &mut md_caches[idx],
                base_ctx,
            )
        },
        || build_preamble_lines(view.entries.is_empty(), view.hidden_turns, base_ctx),
    );

    let max_scroll = render_cache.total_lines().saturating_sub(inner_height);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let clamped_scroll = view.scroll.clamp(max_scroll_u16);
    let start = max_scroll.saturating_sub(usize::from(clamped_scroll));

    let visible = render_cache.collect_viewport(start, inner_height, area, hits);
    frame.render_widget(Paragraph::new(visible), area);
}

pub(super) fn render_transcript(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let entries = app.visible_entries();
    let entry_offset = app.entries().len().saturating_sub(entries.len());
    render_entries(
        EntriesView {
            entries,
            entry_revs: app.entry_revs().slice_from(entry_offset),
            collection_rev: app.entry_revs().collection_rev(),
            entry_offset,
            hidden_turns: app.hidden_turns(),
            scroll: app.scroll_state(),
            expand_overrides: app.expand_overrides(),
            expand_rev: app.expand_revision(),
            markdown_caches: app.markdown_caches(),
            render_cache: app.transcript_render_cache(),
            spinner_tick: app.spinner_tick(),
            surface: CodeBlockSurface::Transcript,
            copied_block: app.copied_code_block(),
            pane_target: Some(HitTarget::TranscriptPane),
            now: app.task_clock_now(),
        },
        ctx,
        config,
        frame,
        area,
        hits,
    );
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
    app.set_viewport_height(area.height);
    let inner_height = usize::from(area.height);
    let running_glyph = config.glyphs.tool_running_frame(app.spinner_tick());
    let entries = app.entries();
    let base_ctx = TranscriptCtx {
        render: RenderCtx {
            width: area.width,
            expanded: state.expand.default_expanded(),
            ..ctx
        },
        config,
        running_glyph,
        inner_width: area.width,
        ascii: config.glyphs.is_ascii(),
        copy_label: None,
        copied_label: None,
        surface: CodeBlockSurface::Transcript,
        copied_block: None,
        now: app.task_clock_now(),
        show_expand_hint: true,
    };
    let style = TranscriptStyleKey {
        width: area.width,
        density: config.chrome.density,
        prefixes: config.chrome.prefixes.clone(),
        glyphs: config.glyphs.clone(),
        theme: ctx.theme.clone(),
        copy_buttons: false,
        show_expand_hint: true,
    };

    let mut md_caches = app.markdown_caches().borrow_mut();
    if entries.is_empty() {
        md_caches.clear();
    } else {
        md_caches.resize_with(entries.len(), MarkdownCache::new);
    }

    let mut render_cache = app.transcript_render_cache().borrow_mut();
    render_cache.sync(
        TranscriptCacheSync {
            entries,
            entry_revs: app.entry_revs().slice_from(0),
            collection_rev: app.entry_revs().collection_rev(),
            entry_offset: 0,
            hidden_turns: 0,
            default_expanded: state.expand.default_expanded(),
            expand_overrides: state.expand.overrides(),
            expand_rev: state.expand.revision(),
            surface_copied_block: None,
            highlight_user_turn: Some(state.selected_turn),
            rewind_file_counts: state.per_turn_file_counts(),
            style: &style,
            running_glyph,
            now: base_ctx.now,
        },
        |idx, entry, expanded, selected, rewind_file_count| {
            render_entry_for_cache(
                entry,
                idx,
                expanded,
                selected,
                rewind_file_count,
                &mut md_caches[idx],
                base_ctx,
            )
        },
        || build_preamble_lines(entries.is_empty(), 0, base_ctx),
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
        inner_width,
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
    let mut caches: Vec<MarkdownCache> = (0..entries.len()).map(|_| MarkdownCache::new()).collect();
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            push_entry_separator(&mut lines, ctx);
        }
        _ = render_transcript_entry(
            &mut lines,
            &mut code_hits,
            entry,
            idx,
            false,
            &mut caches[idx],
            ctx,
        );
    }
    lines
}

fn build_preamble_lines(
    entries_empty: bool,
    hidden_turns: usize,
    ctx: TranscriptCtx<'_>,
) -> Vec<Line<'static>> {
    let mut raw_lines = Vec::new();
    if entries_empty && hidden_turns == 0 {
        raw_lines.push(Line::from(Span::styled(
            "Type a prompt below and press Enter to begin (/help for commands).",
            ctx.render.theme.chrome.muted,
        )));
    } else {
        push_hidden_turns_banner(&mut raw_lines, hidden_turns, !entries_empty, ctx);
    }
    wrap_owned_lines_with_offsets(raw_lines, usize::from(ctx.inner_width)).0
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
    let mut raw_lines = Vec::new();
    let mut raw_code_hits = Vec::new();
    let (toggleable, raw_show_all) = render_transcript_entry(
        &mut raw_lines,
        &mut raw_code_hits,
        entry,
        abs_idx,
        selected,
        cache,
        entry_ctx,
    );
    if rewind_file_count > 0
        && let Some(tail_line) = raw_lines.last_mut()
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
    }
    let (lines, raw_to_wrapped) =
        wrap_owned_lines_with_offsets(raw_lines, usize::from(base_ctx.inner_width));
    let code_hits = raw_code_hits
        .into_iter()
        .map(|hit| CachedCodeBlockHit {
            row: raw_to_wrapped[hit.raw_line],
            col_offset: hit.col_offset,
            width: hit.width,
            id: hit.id,
            code: hit.code,
        })
        .collect();
    let show_all_hit = raw_show_all.map(|hit| CachedActionHit {
        row: raw_to_wrapped[hit.raw_line],
        col_offset: hit.col_offset,
        width: hit.width,
    });
    RenderedCachedEntry {
        lines,
        code_hits,
        show_all_hit,
        toggleable,
    }
}

fn wrap_owned_lines_with_offsets(
    raw_lines: Vec<Line<'static>>,
    width: usize,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let options = WrapOptions::new(width).hanging_indent(true);
    let mut wrapped = Vec::with_capacity(raw_lines.len());
    let mut offsets = Vec::with_capacity(raw_lines.len() + 1);
    for line in raw_lines {
        offsets.push(wrapped.len());
        wrapped.extend(wrap_owned_line(line, &options));
    }
    offsets.push(wrapped.len());
    (wrapped, offsets)
}
fn render_transcript_entry(
    lines: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<RawCodeBlockHit>,
    entry: &TranscriptEntry,
    entry_idx: usize,
    is_selected: bool,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> (bool, Option<RenderedActionHit>) {
    match entry {
        TranscriptEntry::User(text) => {
            render_user_entry(lines, text, is_selected, ctx);
            (false, None)
        }
        TranscriptEntry::Thinking(text) => {
            let show_all = render_thinking_entry(lines, text, ctx);
            (text.trim_end().contains('\n'), show_all)
        }
        TranscriptEntry::Assistant(text) => {
            render_assistant_entry(lines, code_hits, text, entry_idx, cache, ctx);
            (false, None)
        }
        TranscriptEntry::ToolCall {
            name,
            arguments,
            summary,
            status,
            display,
            started_at,
            duration,
            ..
        } => {
            let view = super::tool_call::ToolCallView {
                name,
                arguments,
                summary: summary.as_deref(),
                status,
                display: display.as_ref(),
                started_at: *started_at,
                duration: *duration,
            };
            let show_all = render_tool_call_entry(lines, view, ctx);
            (true, show_all)
        }
        TranscriptEntry::System(text) => {
            render_system_entry(lines, text, ctx);
            (false, None)
        }
        TranscriptEntry::Markdown(text) => {
            render_markdown_entry(lines, code_hits, text, entry_idx, cache, ctx);
            (false, None)
        }
        TranscriptEntry::Shell {
            command,
            output,
            exit_code,
            injected,
        } => {
            let show_all = render_shell_entry(
                lines,
                command,
                output,
                *exit_code,
                *injected,
                is_selected,
                ctx,
            );
            (true, show_all)
        }
        TranscriptEntry::CompactionSummary {
            summary,
            archived_session_id,
            archived_seq_range,
        } => {
            let show_all = render_compaction_summary_entry(
                lines,
                code_hits,
                CompactionSummaryView {
                    summary,
                    archived_session_id: archived_session_id.as_deref(),
                    archived_seq_range: *archived_seq_range,
                },
                entry_idx,
                cache,
                ctx,
            );
            (true, show_all)
        }
        TranscriptEntry::Recap { content } => {
            render_recap_card_entry(lines, code_hits, content, entry_idx, cache, ctx);
            (false, None)
        }
    }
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

fn push_entry_separator(lines: &mut Vec<Line<'static>>, ctx: TranscriptCtx<'_>) {
    match ctx.config.chrome.density {
        Density::Compact => {}
        Density::Normal => lines.push(Line::default()),
    }
}

fn render_user_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    selected: bool,
    ctx: TranscriptCtx<'_>,
) {
    let theme = ctx.render.theme;
    let (prefix_style, body_style) = if selected {
        (theme.overlay.selected, theme.overlay.selected)
    } else {
        (theme.message.user_prefix, theme.message.user_body)
    };
    push_prefixed_text(
        out,
        text,
        &ctx.config.chrome.prefixes.user,
        prefix_style,
        body_style,
        ctx.inner_width,
    );
}

fn render_thinking_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    ctx: TranscriptCtx<'_>,
) -> Option<RenderedActionHit> {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return None;
    }

    if !ctx.render.expanded && trimmed.contains('\n') {
        render_collapsed_thinking_entry(out, trimmed, ctx);
        return None;
    }

    let theme = ctx.render.theme;
    let prefix = &ctx.config.chrome.prefixes.thinking;

    let total_raw = trimmed.split('\n').count();
    let mut body_lines = Vec::new();
    let pre_omitted = if total_raw > INLINE_MAX_BODY_LINES {
        let mut tail: Vec<&str> = trimmed.split('\n').rev().take(INLINE_TAIL_LINES).collect();
        tail.reverse();
        push_prefixed_wrapped_lines(
            &mut body_lines,
            trimmed
                .split('\n')
                .take(INLINE_HEAD_LINES)
                .chain(tail)
                .map(|raw_line| {
                    Line::from(Span::styled(
                        crate::sanitize_body_line(raw_line),
                        theme.message.thinking_body,
                    ))
                }),
            prefix,
            theme.message.thinking_prefix,
            ctx.inner_width,
            false,
            None,
        );
        total_raw - INLINE_HEAD_LINES - INLINE_TAIL_LINES
    } else {
        push_prefixed_text(
            &mut body_lines,
            trimmed,
            prefix,
            theme.message.thinking_prefix,
            theme.message.thinking_body,
            ctx.inner_width,
        );
        0
    };

    let cont = prefix.continuation();
    let prefix_width = cont.width();
    bound_inline_body_lines(
        out,
        body_lines,
        None,
        &BoundedBodySpec {
            prefix: Span::styled(cont.into_owned(), theme.message.thinking_prefix),
            prefix_width,
            inner_width: ctx.inner_width,
            pre_omitted,
            theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    )
}

fn render_collapsed_thinking_entry(
    out: &mut Vec<Line<'static>>,
    trimmed: &str,
    ctx: TranscriptCtx<'_>,
) {
    let theme = ctx.render.theme;
    let body_style = theme.message.thinking_body;
    let extra_lines = trimmed.split('\n').count().saturating_sub(1);

    let preview_spans = trimmed
        .split('\n')
        .find_map(|raw_line| {
            let rendered =
                trim_spans_whitespace(render_inline_markdown(raw_line, body_style, theme));
            (!rendered.is_empty()).then_some(rendered)
        })
        .unwrap_or_else(|| vec![Span::styled("...", body_style)]);

    let mut preview_spans = truncate_spans_to_width(
        preview_spans,
        THINKING_PREVIEW_MAX_COLS,
        ctx.ascii,
        body_style,
    );

    let noun = crate::pluralize(extra_lines, "line", "lines");
    preview_spans.push(Span::styled(
        format!(" (+{extra_lines} {noun})"),
        body_style,
    ));

    let marker = ctx.config.glyphs.tool_collapsed.as_str();
    let marker_span = Span::styled(
        super::tool_call::fold_marker_prefix(marker),
        theme.chrome.muted,
    );
    let indent_width = marker_span.width();
    let width = usize::from(ctx.inner_width);
    // Require 3 content columns after the gutter so wide glyphs and ASCII "..." still fit.
    if width > indent_width + 2 {
        let options = WrapOptions::new(width)
            .initial_indent(vec![marker_span])
            .subsequent_indent(vec![Span::raw(" ".repeat(indent_width))]);
        out.extend(wrap_owned_line(Line::from(preview_spans), &options));
    } else {
        preview_spans.insert(0, marker_span);
        out.extend(wrap_owned_line(
            Line::from(preview_spans),
            &WrapOptions::new(width),
        ));
    }
}

fn trim_spans_whitespace(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut trimmed = Vec::with_capacity(spans.len());
    let mut leading = true;

    for span in spans {
        let content = if leading {
            let rest = span.content.trim_start();
            if rest.is_empty() {
                continue;
            }
            leading = false;
            if rest.len() == span.content.len() {
                span.content
            } else {
                Cow::Owned(rest.to_owned())
            }
        } else {
            span.content
        };
        trimmed.push(Span::styled(content, span.style));
    }

    while let Some(last) = trimmed.last_mut() {
        let trimmed_len = last.content.trim_end().len();
        if trimmed_len == 0 {
            _ = trimmed.pop();
        } else {
            if trimmed_len < last.content.len() {
                last.content.to_mut().truncate(trimmed_len);
            }
            break;
        }
    }

    trimmed
}

fn render_entry_markdown(
    text: &str,
    width: Option<u16>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> RenderedMarkdown {
    let md_opts = MarkdownOptions::new(ctx.render.theme)
        .width(width)
        .ascii(ctx.ascii)
        .copy_label(ctx.copy_label);
    let mut rendered = render_markdown_incremental_with_anchors(cache, text, &md_opts);
    if let Some(copied) = ctx.copied_block
        && copied.surface == ctx.surface
        && copied.entry_idx == entry_idx
        && let Some(label) = ctx.copied_label
    {
        apply_copied_feedback(
            &mut rendered,
            copied.block_idx,
            label,
            ctx.render.theme.tool.ok,
        );
    }
    rendered
}

fn render_assistant_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<RawCodeBlockHit>,
    text: &str,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    let prefix = &ctx.config.chrome.prefixes.assistant;
    let content_width = prefix.content_width(ctx.inner_width);
    let rendered = render_entry_markdown(text, Some(content_width), entry_idx, cache, ctx);
    push_prefixed_wrapped_lines(
        out,
        rendered.lines,
        prefix,
        ctx.render.theme.message.assistant_prefix,
        ctx.inner_width,
        true,
        Some((&rendered.copy_anchors, ctx.surface, entry_idx, code_hits)),
    );
}

fn render_tool_call_entry(
    out: &mut Vec<Line<'static>>,
    view: super::tool_call::ToolCallView<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<RenderedActionHit> {
    super::tool_call::render_tool_call_with_action(
        out,
        view,
        super::tool_call::ToolCallCtx {
            render: ctx.render,
            glyphs: &ctx.config.glyphs,
            running_glyph: ctx.running_glyph,
            inner_width: ctx.inner_width,
            ascii: ctx.ascii,
            now: ctx.now,
        },
        ctx.show_expand_hint,
    )
}

fn render_system_entry(out: &mut Vec<Line<'static>>, text: &str, ctx: TranscriptCtx<'_>) {
    let style = ctx.render.theme.message.system;
    push_prefixed_text(
        out,
        text,
        &ctx.config.chrome.prefixes.system,
        style,
        style,
        ctx.inner_width,
    );
}

fn render_markdown_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<RawCodeBlockHit>,
    text: &str,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    let base_line = out.len();
    let rendered = render_entry_markdown(text, Some(ctx.inner_width), entry_idx, cache, ctx);
    out.extend(rendered.lines);
    for anchor in rendered.copy_anchors {
        code_hits.push(RawCodeBlockHit {
            raw_line: base_line + anchor.line_idx,
            col_offset: anchor.col_offset,
            width: anchor.width,
            id: CodeBlockId {
                surface: ctx.surface,
                entry_idx,
                block_idx: anchor.block_idx,
            },
            code: anchor.code,
        });
    }
}

fn render_shell_entry(
    out: &mut Vec<Line<'static>>,
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    injected: bool,
    selected: bool,
    ctx: TranscriptCtx<'_>,
) -> Option<RenderedActionHit> {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let ok = exit_code == Some(0);
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let icon = if ok {
        glyphs.tool_ok.as_str()
    } else {
        glyphs.tool_error.as_str()
    };
    let (marker_style, status_style, muted_style, body_style) = if selected {
        (
            theme.overlay.selected,
            theme.overlay.selected,
            theme.overlay.selected,
            theme.overlay.selected,
        )
    } else {
        (
            theme.chrome.muted,
            if ok { theme.tool.ok } else { theme.tool.error },
            theme.chrome.muted,
            theme.tool.body,
        )
    };

    let name = format!("!{command}");
    let exit_label = exit_code.map_or_else(|| "err".to_owned(), |c| format!("exit {c}"));
    let meta = if injected {
        exit_label
    } else {
        format!("[local]  {exit_label}")
    };

    out.push(super::tool_call::build_header_line(
        super::tool_call::HeaderParts {
            marker,
            marker_style,
            icon,
            name: &name,
            header_style: status_style,
            target: None,
            target_style: body_style,
            badge: Some(super::tool_call::HeaderBadge::Text(
                Cow::Borrowed(&meta),
                muted_style,
            )),
            duration: None,
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    if output.is_empty() {
        return None;
    }

    let gutter_ctx = super::tool_call::GutterCtx::new(
        theme,
        marker,
        !ok,
        ctx.inner_width,
        ctx.ascii,
        selected.then_some(theme.overlay.selected),
    );

    if ctx.render.expanded {
        render_expanded_shell_body(out, output, body_style, gutter_ctx, ctx)
    } else {
        let mut lines = output.lines();
        for line in lines.by_ref().take(SHELL_COLLAPSED_LINES) {
            let clean = super::tool_call::sanitize_body_line(line);
            super::tool_call::push_gutter_line(
                out,
                Line::from(Span::styled(clean.into_owned(), body_style)),
                &gutter_ctx,
            );
        }
        let omitted = lines.count();
        if omitted > 0 {
            super::tool_call::push_truncated_notice(out, Some(omitted), &gutter_ctx);
        }
        None
    }
}

fn render_expanded_shell_body(
    out: &mut Vec<Line<'static>>,
    output: &str,
    body_style: Style,
    gutter_ctx: super::tool_call::GutterCtx<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<RenderedActionHit> {
    let total_raw = output.lines().count();
    let mut body_lines = Vec::new();
    let pre_omitted = if total_raw > INLINE_MAX_BODY_LINES {
        let mut tail: Vec<&str> = output.lines().rev().take(INLINE_TAIL_LINES).collect();
        tail.reverse();
        for line in output.lines().take(INLINE_HEAD_LINES).chain(tail) {
            let clean = super::tool_call::sanitize_body_line(line);
            super::tool_call::push_gutter_line(
                &mut body_lines,
                Line::from(Span::styled(clean.into_owned(), body_style)),
                &gutter_ctx,
            );
        }
        total_raw - INLINE_HEAD_LINES - INLINE_TAIL_LINES
    } else {
        for line in output.lines() {
            let clean = super::tool_call::sanitize_body_line(line);
            super::tool_call::push_gutter_line(
                &mut body_lines,
                Line::from(Span::styled(clean.into_owned(), body_style)),
                &gutter_ctx,
            );
        }
        0
    };
    let prefix_width = gutter_ctx.gutter.content.width();
    bound_inline_body_lines(
        out,
        body_lines,
        None,
        &BoundedBodySpec {
            prefix: gutter_ctx.gutter,
            prefix_width,
            inner_width: ctx.inner_width,
            pre_omitted,
            theme: ctx.render.theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    )
}

#[derive(Clone, Copy)]
struct CompactionSummaryView<'a> {
    summary: &'a str,
    archived_session_id: Option<&'a str>,
    archived_seq_range: Option<(i64, i64)>,
}

fn render_compaction_summary_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<RawCodeBlockHit>,
    view: CompactionSummaryView<'_>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> Option<RenderedActionHit> {
    let CompactionSummaryView {
        summary,
        archived_session_id,
        archived_seq_range,
    } = view;
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let preview = (!ctx.render.expanded)
        .then(|| {
            summary
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| super::tool_call::sanitize_body_line(line).into_owned())
        })
        .flatten();
    let badge_text = archived_seq_range.map(|(start, end)| format!("seq {start}..={end}"));

    out.push(super::tool_call::build_header_line(
        super::tool_call::HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon: glyphs.tool_ok.as_str(),
            name: "Compaction summary",
            header_style: theme.chrome.border_focused,
            target: preview.as_deref(),
            target_style: theme.tool.body,
            badge: badge_text.as_deref().map(|label| {
                super::tool_call::HeaderBadge::Text(Cow::Borrowed(label), theme.chrome.muted)
            }),
            duration: None,
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    let gutter_ctx =
        super::tool_call::GutterCtx::new(theme, marker, false, ctx.inner_width, ctx.ascii, None);

    if ctx.render.expanded {
        render_expanded_compaction_body(out, code_hits, view, entry_idx, cache, gutter_ctx, ctx)
    } else {
        let hint = match (archived_session_id, ctx.show_expand_hint) {
            (Some(session_id), true) => {
                let archive = format_archive_pointer_hint(session_id, archived_seq_range);
                let sep = glyphs.status_separator.trim();
                Some(format!("{archive} {sep} Ctrl+O or click to expand"))
            }
            (Some(session_id), false) => {
                Some(format_archive_pointer_hint(session_id, archived_seq_range))
            }
            (None, true) => Some("Ctrl+O or click to expand".to_owned()),
            (None, false) => None,
        };
        if let Some(hint) = hint {
            super::tool_call::push_gutter_line(
                out,
                Line::from(Span::styled(hint, theme.chrome.muted)),
                &gutter_ctx,
            );
        }
        None
    }
}

fn render_expanded_compaction_body(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<RawCodeBlockHit>,
    view: CompactionSummaryView<'_>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    gutter_ctx: super::tool_call::GutterCtx<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<RenderedActionHit> {
    let mut body_lines = Vec::new();
    let mut body_code_hits = Vec::new();
    let trimmed = view.summary.trim();
    if !trimmed.is_empty() {
        let body_width = u16::try_from(gutter_ctx.body_width).unwrap_or(u16::MAX);
        let rendered = render_entry_markdown(
            trimmed,
            (body_width > 0).then_some(body_width),
            entry_idx,
            cache,
            ctx,
        );
        push_gutter_markdown_lines(
            &mut body_lines,
            rendered,
            &gutter_ctx,
            ctx.surface,
            entry_idx,
            &mut body_code_hits,
        );
    }
    if let Some(session_id) = view.archived_session_id {
        let hint = format_archive_pointer_hint(session_id, view.archived_seq_range);
        super::tool_call::push_gutter_line(
            &mut body_lines,
            Line::from(Span::styled(hint, ctx.render.theme.chrome.muted)),
            &gutter_ctx,
        );
    }
    let prefix_width = gutter_ctx.gutter.content.width();
    let action = bound_inline_body_lines(
        out,
        body_lines,
        Some(&mut body_code_hits),
        &BoundedBodySpec {
            prefix: gutter_ctx.gutter,
            prefix_width,
            inner_width: ctx.inner_width,
            pre_omitted: 0,
            theme: ctx.render.theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    );
    code_hits.extend(body_code_hits);
    action
}

fn render_recap_card_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<RawCodeBlockHit>,
    content: &str,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = glyphs.tool_expanded.as_str();

    out.push(super::tool_call::build_header_line(
        super::tool_call::HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon: glyphs.tool_ok.as_str(),
            name: "Session recap",
            header_style: theme.chrome.border_focused,
            target: None,
            target_style: theme.tool.body,
            badge: Some(super::tool_call::HeaderBadge::Text(
                Cow::Borrowed("read-only"),
                theme.chrome.muted,
            )),
            duration: None,
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    let gutter_ctx =
        super::tool_call::GutterCtx::new(theme, marker, false, ctx.inner_width, ctx.ascii, None);
    let trimmed = content.trim();
    if !trimmed.is_empty() {
        let body_width = u16::try_from(gutter_ctx.body_width).unwrap_or(u16::MAX);
        let rendered = render_entry_markdown(
            trimmed,
            (body_width > 0).then_some(body_width),
            entry_idx,
            cache,
            ctx,
        );
        push_gutter_markdown_lines(
            out,
            rendered,
            &gutter_ctx,
            ctx.surface,
            entry_idx,
            code_hits,
        );
    }
}

fn push_gutter_markdown_lines(
    out: &mut Vec<Line<'static>>,
    rendered: RenderedMarkdown,
    gutter_ctx: &super::tool_call::GutterCtx<'_>,
    surface: CodeBlockSurface,
    entry_idx: usize,
    code_hits: &mut Vec<RawCodeBlockHit>,
) {
    let gutter_w = gutter_ctx.gutter.content.width();
    let mut anchor_idx = 0usize;
    for (idx, line) in rendered.lines.into_iter().enumerate() {
        let raw_line = out.len();
        while let Some(anchor) = rendered.copy_anchors.get(anchor_idx) {
            if anchor.line_idx != idx {
                break;
            }
            code_hits.push(RawCodeBlockHit {
                raw_line,
                col_offset: gutter_w + anchor.col_offset,
                width: anchor.width,
                id: CodeBlockId {
                    surface,
                    entry_idx,
                    block_idx: anchor.block_idx,
                },
                code: anchor.code.clone(),
            });
            anchor_idx += 1;
        }
        super::tool_call::push_gutter_markdown_line(out, line, gutter_ctx);
    }
}

pub(super) fn format_archive_pointer_hint(
    session_id: &str,
    archived_seq_range: Option<(i64, i64)>,
) -> String {
    let clean_id = super::tool_call::sanitize_body_line(session_id);
    match archived_seq_range {
        Some((start, end)) => {
            format!("Archived seq {start}..={end}: ox sessions show {clean_id} --full")
        }
        None => format!("Archived history: ox sessions show {clean_id} --full"),
    }
}

fn push_prefixed_text(
    out: &mut Vec<Line<'static>>,
    text: &str,
    prefix: &MessagePrefix,
    prefix_style: Style,
    body_style: Style,
    width: u16,
) {
    push_prefixed_wrapped_lines(
        out,
        text.split('\n').map(|raw_line| {
            Line::from(Span::styled(
                crate::sanitize_body_line(raw_line),
                body_style,
            ))
        }),
        prefix,
        prefix_style,
        width,
        false,
        None,
    );
}

type PrefixedAnchorSink<'a> = (
    &'a [CodeBlockCopyAnchor],
    CodeBlockSurface,
    usize,
    &'a mut Vec<RawCodeBlockHit>,
);

fn push_prefixed_wrapped_lines<'a>(
    out: &mut Vec<Line<'static>>,
    lines: impl IntoIterator<Item = Line<'a>>,
    prefix: &MessagePrefix,
    prefix_style: Style,
    width: u16,
    hanging_indent: bool,
    mut anchors: Option<PrefixedAnchorSink<'_>>,
) {
    let first = prefix.first();
    let continuation = prefix.continuation();
    let first_width = first.width();
    let cont_width = continuation.width();
    let first_indent = if first.is_empty() {
        Vec::new()
    } else {
        vec![Span::styled(first, prefix_style)]
    };
    let cont_indent = if continuation.is_empty() {
        Vec::new()
    } else {
        vec![Span::styled(continuation.as_ref(), prefix_style)]
    };

    let width = usize::from(width);
    let first_options = WrapOptions::new(width)
        .initial_indent(first_indent)
        .subsequent_indent(cont_indent.clone())
        .hanging_indent(hanging_indent);
    let rest_options = WrapOptions::new(width)
        .initial_indent(cont_indent.clone())
        .subsequent_indent(cont_indent)
        .hanging_indent(hanging_indent);

    let mut anchor_idx = 0usize;
    for (idx, line) in lines.into_iter().enumerate() {
        let raw_line = out.len();
        if let Some((copy_anchors, surface, entry_idx, code_hits)) = anchors.as_mut() {
            let indent_w = if idx == 0 { first_width } else { cont_width };
            while let Some(anchor) = copy_anchors.get(anchor_idx) {
                if anchor.line_idx != idx {
                    break;
                }
                code_hits.push(RawCodeBlockHit {
                    raw_line,
                    col_offset: indent_w + anchor.col_offset,
                    width: anchor.width,
                    id: CodeBlockId {
                        surface: *surface,
                        entry_idx: *entry_idx,
                        block_idx: anchor.block_idx,
                    },
                    code: anchor.code.clone(),
                });
                anchor_idx += 1;
            }
        }
        let options = if idx == 0 {
            &first_options
        } else {
            &rest_options
        };
        out.extend(wrap_line(&line, options));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::text::Line;
    use ratatui::widgets::Paragraph;

    use crate::app::{ExpandOverrides, TranscriptEntry};
    use crate::render::hit_map::HitMap;
    use crate::render::transcript_cache::{
        RenderedCachedEntry, TranscriptCacheSync, TranscriptRenderCache, TranscriptStyleKey,
    };
    use crate::style::config::{Density, TuiConfig};
    use crate::style::theme::Theme;
    use crate::test_support::buffer_text;

    #[test]
    fn transcript_render_cache_slices_past_u16_max_without_clamping() {
        let total = usize::from(u16::MAX) + 50;
        let entries = vec![TranscriptEntry::System("synthetic".into())];
        let revs = [1u64];
        let theme = Theme::default();
        let config = TuiConfig::default();
        let style = TranscriptStyleKey {
            width: 40,
            density: Density::Normal,
            prefixes: config.chrome.prefixes.clone(),
            glyphs: config.glyphs.clone(),
            theme,
            copy_buttons: false,
            show_expand_hint: true,
        };

        let mut cache = TranscriptRenderCache::new();
        let overrides = ExpandOverrides::new();
        cache.sync(
            TranscriptCacheSync {
                entries: &entries,
                entry_revs: &revs,
                collection_rev: 1,
                entry_offset: 0,
                hidden_turns: 0,
                default_expanded: false,
                expand_overrides: &overrides,
                expand_rev: 0,
                surface_copied_block: None,
                highlight_user_turn: None,
                rewind_file_counts: &[],
                style: &style,
                running_glyph: "*",
                now: Instant::now(),
            },
            |_, _, _, _, _| RenderedCachedEntry {
                lines: (0..total)
                    .map(|idx| Line::raw(format!("transcript-row-{idx}")))
                    .collect(),
                code_hits: Vec::new(),
                show_all_hit: None,
                toggleable: false,
            },
            Vec::new,
        );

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
        assert!(
            rendered.contains(&format!("transcript-row-{}", total - 1)),
            "tail row past u16::MAX must render cleanly:\n{rendered}"
        );
        assert!(
            rendered.contains(&format!("transcript-row-{start}")),
            "first visible row at start={start} must render cleanly:\n{rendered}"
        );
        assert!(
            !rendered.contains(&format!("transcript-row-{}", u16::MAX)),
            "output must not clamp to u16::MAX:\n{rendered}"
        );
    }
}
