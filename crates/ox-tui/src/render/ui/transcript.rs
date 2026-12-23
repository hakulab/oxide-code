//! Transcript rendering and entry formatting.

use std::borrow::Cow;
use std::cell::RefCell;
use std::ops::Range;
use std::time::Instant;

use ox_protocol::display::{MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, truncate_display_text};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use crate::app::{
    App, CodeBlockId, CodeBlockSurface, ExpandOverrides, RewindState, ScrollState, TranscriptEntry,
};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{
    CodeBlockCopyAnchor, MarkdownCache, MarkdownOptions, RenderedMarkdown, apply_copied_feedback,
    render_inline_markdown, render_markdown_incremental_with_anchors,
};
use crate::render::wrapping::{WrapOptions, truncate_spans_to_width, wrap_line, wrap_owned_line};
use crate::style::config::{Density, MessagePrefix, TuiConfig};
use crate::style::theme::RenderCtx;

const SHELL_COLLAPSED_LINES: usize = 3;
const THINKING_PREVIEW_MAX_COLS: usize = 60;

#[derive(Clone, Copy)]
struct TranscriptCtx<'a> {
    render: RenderCtx<'a>,
    expand_overrides: Option<&'a ExpandOverrides>,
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

impl TranscriptCtx<'_> {
    fn is_entry_expanded(&self, entry_idx: usize) -> bool {
        self.expand_overrides
            .map_or(self.render.expanded, |overrides| {
                overrides.is_expanded(self.render.expanded, entry_idx)
            })
    }
}

struct RawEntrySpan {
    raw_range: Range<usize>,
    target: HitTarget,
}

struct RawCodeBlockHit {
    raw_line: usize,
    col_offset: usize,
    width: usize,
    id: CodeBlockId,
    code: String,
}

struct BuiltTranscript {
    lines: Vec<Line<'static>>,
    selected_range: Option<Range<usize>>,
    raw_spans: Vec<RawEntrySpan>,
    code_hits: Vec<RawCodeBlockHit>,
}

struct TranscriptHitTables<'a> {
    raw_spans: &'a [RawEntrySpan],
    code_hits: &'a [RawCodeBlockHit],
    raw_to_wrapped: &'a [usize],
}

#[derive(Clone, Copy)]
struct PreparedTranscript<'a> {
    area: Rect,
    inner_height: usize,
    ctx: TranscriptCtx<'a>,
}

#[derive(Clone, Copy)]
pub(super) struct EntriesView<'a> {
    pub(super) entries: &'a [TranscriptEntry],
    pub(super) entry_offset: usize,
    pub(super) hidden_turns: usize,
    pub(super) scroll: &'a ScrollState,
    pub(super) expand_overrides: &'a ExpandOverrides,
    pub(super) markdown_caches: &'a RefCell<Vec<MarkdownCache>>,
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
    let copy_label = config.glyphs.code_copy_label();
    let copied_label = config.glyphs.code_copied_label();
    let prepared = PreparedTranscript {
        area,
        inner_height: usize::from(area.height),
        ctx: TranscriptCtx {
            render: RenderCtx {
                width: area.width,
                ..ctx
            },
            expand_overrides: Some(view.expand_overrides),
            config,
            running_glyph: config.glyphs.tool_running_frame(view.spinner_tick),
            inner_width: area.width,
            ascii: config.glyphs.is_ascii(),
            copy_label: Some(copy_label.as_ref()),
            copied_label: Some(copied_label.as_ref()),
            surface: view.surface,
            copied_block: view.copied_block,
            now: view.now,
            show_expand_hint: true,
        },
    };
    let mut caches = view.markdown_caches.borrow_mut();
    let built = build_transcript_lines(
        view.entries,
        view.entry_offset,
        view.hidden_turns,
        None,
        prepared.ctx,
        &mut caches,
    );
    let (lines, raw_to_wrapped) =
        wrap_owned_lines_with_offsets(built.lines, usize::from(prepared.ctx.inner_width));

    let max_scroll = lines.len().saturating_sub(prepared.inner_height);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let clamped_scroll = view.scroll.clamp(max_scroll_u16);
    let start = max_scroll.saturating_sub(usize::from(clamped_scroll));

    finish_transcript_render(
        prepared,
        lines,
        &TranscriptHitTables {
            raw_spans: &built.raw_spans,
            code_hits: &built.code_hits,
            raw_to_wrapped: &raw_to_wrapped,
        },
        start,
        frame,
        hits,
    );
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
            entry_offset,
            hidden_turns: app.hidden_turns(),
            scroll: app.scroll_state(),
            expand_overrides: app.expand_overrides(),
            markdown_caches: app.markdown_caches(),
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
    let prepared = prepare_transcript_frame(app, state, ctx, config, area);
    let mut caches = app.markdown_caches().borrow_mut();
    let built = build_transcript_lines(app.entries(), 0, 0, Some(state), prepared.ctx, &mut caches);
    let (lines, raw_to_wrapped) =
        wrap_owned_lines_with_offsets(built.lines, usize::from(prepared.ctx.inner_width));
    let selected_wrapped_start = built
        .selected_range
        .map(|range| raw_to_wrapped[range.start]);

    let max_scroll = lines.len().saturating_sub(prepared.inner_height);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);

    if state.needs_scroll_to_selected.get() {
        if let Some(target_y) = selected_wrapped_start {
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

    finish_transcript_render(
        prepared,
        lines,
        &TranscriptHitTables {
            raw_spans: &built.raw_spans,
            code_hits: &built.code_hits,
            raw_to_wrapped: &raw_to_wrapped,
        },
        start,
        frame,
        hits,
    );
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
        expand_overrides: None,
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
    let mut caches = Vec::new();
    build_transcript_lines(entries, 0, 0, None, ctx, &mut caches).lines
}

fn prepare_transcript_frame<'a>(
    app: &'a App,
    state: &'a RewindState,
    ctx: RenderCtx<'a>,
    config: &'a TuiConfig,
    area: Rect,
) -> PreparedTranscript<'a> {
    let ascii = config.glyphs.is_ascii();
    let inner_width = area.width;
    let viewport_height = area.height;
    app.set_viewport_height(viewport_height);

    PreparedTranscript {
        area,
        inner_height: usize::from(viewport_height),
        ctx: TranscriptCtx {
            render: RenderCtx {
                expanded: state.expand.default_expanded(),
                ..ctx
            },
            expand_overrides: Some(state.expand.overrides()),
            config,
            running_glyph: config.glyphs.tool_running_frame(app.spinner_tick()),
            inner_width,
            ascii,
            copy_label: None,
            copied_label: None,
            surface: CodeBlockSurface::Transcript,
            copied_block: None,
            now: app.task_clock_now(),
            show_expand_hint: true,
        },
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

fn finish_transcript_render(
    prepared: PreparedTranscript<'_>,
    lines: Vec<Line<'static>>,
    tables: &TranscriptHitTables<'_>,
    start: usize,
    frame: &mut Frame,
    hits: &mut HitMap,
) {
    record_visible_entry_hits(tables, start, prepared.inner_height, prepared.area, hits);

    let visible: Vec<Line<'static>> = lines
        .into_iter()
        .skip(start)
        .take(prepared.inner_height)
        .collect();
    frame.render_widget(Paragraph::new(visible), prepared.area);
}

fn record_visible_entry_hits(
    tables: &TranscriptHitTables<'_>,
    visible_start: usize,
    inner_height: usize,
    content_rect: Rect,
    hits: &mut HitMap,
) {
    let visible_end = visible_start.saturating_add(inner_height);
    for span in tables.raw_spans {
        let wrapped_start = tables.raw_to_wrapped[span.raw_range.start];
        let wrapped_end = tables.raw_to_wrapped[span.raw_range.end];
        let vis_start = wrapped_start.max(visible_start);
        let vis_end = wrapped_end.min(visible_end);
        if vis_start < vis_end {
            let rel_y = u16::try_from(vis_start - visible_start).unwrap_or(u16::MAX);
            let height = u16::try_from(vis_end - vis_start).unwrap_or(u16::MAX);
            hits.push(
                Rect::new(
                    content_rect.x,
                    content_rect.y.saturating_add(rel_y),
                    content_rect.width,
                    height,
                ),
                span.target,
            );
        }
    }
    for hit in tables.code_hits {
        let wrapped_row = tables.raw_to_wrapped[hit.raw_line];
        if wrapped_row >= visible_start && wrapped_row < visible_end {
            hits.push_code_block_copy(
                content_rect,
                wrapped_row - visible_start,
                hit.col_offset,
                hit.width,
                hit.id,
                hit.code.clone(),
            );
        }
    }
}

fn build_transcript_lines(
    entries: &[TranscriptEntry],
    entry_offset: usize,
    hidden_turns: usize,
    rewind: Option<&RewindState>,
    ctx: TranscriptCtx<'_>,
    markdown_caches: &mut Vec<MarkdownCache>,
) -> BuiltTranscript {
    if entries.is_empty() && hidden_turns == 0 {
        markdown_caches.clear();
        return BuiltTranscript {
            lines: vec![Line::from(Span::styled(
                "Type a prompt below and press Enter to begin (/help for commands).",
                ctx.render.theme.chrome.muted,
            ))],
            selected_range: None,
            raw_spans: Vec::new(),
            code_hits: Vec::new(),
        };
    }

    markdown_caches.resize_with(entries.len(), MarkdownCache::new);

    let mut lines = Vec::new();
    let mut selected_range = None;
    let mut raw_spans = Vec::new();
    let mut code_hits = Vec::new();
    let mut user_turn_idx = 0usize;
    push_hidden_turns_banner(&mut lines, hidden_turns, !entries.is_empty(), ctx);

    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            push_entry_separator(&mut lines, ctx);
        }

        let is_turn = entry.is_user_turn_entry();
        let is_selected =
            is_turn && rewind.is_some_and(|state| state.selected_turn == user_turn_idx);
        let entry_start = lines.len();
        let abs_idx = entry_offset + idx;
        let entry_ctx = TranscriptCtx {
            render: RenderCtx {
                expanded: ctx.is_entry_expanded(abs_idx),
                ..ctx.render
            },
            ..ctx
        };

        let toggleable = render_transcript_entry(
            &mut lines,
            &mut code_hits,
            entry,
            abs_idx,
            is_selected,
            &mut markdown_caches[idx],
            entry_ctx,
        );
        if toggleable && lines.len() > entry_start {
            raw_spans.push(RawEntrySpan {
                raw_range: entry_start..lines.len(),
                target: HitTarget::TranscriptToggleEntry(abs_idx),
            });
        }

        if is_turn {
            if let Some(state) = rewind {
                let file_count = state.files_for_turn(user_turn_idx);
                if file_count > 0
                    && lines.len() > entry_start
                    && let Some(tail_line) = lines.last_mut()
                {
                    let file_word = crate::pluralize(file_count, "file", "files");
                    let badge_style = if is_selected {
                        ctx.render.theme.overlay.selected
                    } else {
                        ctx.render.theme.chrome.muted
                    };
                    tail_line.spans.push(Span::styled(
                        format!(" [{file_count} {file_word}]"),
                        badge_style,
                    ));
                }
            }
            let raw_range = entry_start..lines.len();
            if is_selected {
                selected_range = Some(raw_range.clone());
            }
            if rewind.is_some() {
                raw_spans.push(RawEntrySpan {
                    raw_range,
                    target: HitTarget::RewindTurn(user_turn_idx),
                });
            }
            user_turn_idx += 1;
        }
    }
    BuiltTranscript {
        lines,
        selected_range,
        raw_spans,
        code_hits,
    }
}

fn render_transcript_entry(
    lines: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<RawCodeBlockHit>,
    entry: &TranscriptEntry,
    entry_idx: usize,
    is_selected: bool,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> bool {
    match entry {
        TranscriptEntry::User(text) => {
            render_user_entry(lines, text, is_selected, ctx);
            false
        }
        TranscriptEntry::Thinking(text) => {
            render_thinking_entry(lines, text, ctx);
            text.trim_end().contains('\n')
        }
        TranscriptEntry::Assistant(text) => {
            render_assistant_entry(lines, code_hits, text, entry_idx, cache, ctx);
            false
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
            render_tool_call_entry(lines, view, ctx);
            true
        }
        TranscriptEntry::System(text) => {
            render_system_entry(lines, text, ctx);
            false
        }
        TranscriptEntry::Markdown(text) => {
            render_markdown_entry(lines, code_hits, text, entry_idx, cache, ctx);
            false
        }
        TranscriptEntry::Shell {
            command,
            output,
            exit_code,
            injected,
        } => {
            render_shell_entry(
                lines,
                command,
                output,
                *exit_code,
                *injected,
                is_selected,
                ctx,
            );
            true
        }
        TranscriptEntry::CompactionSummary {
            summary,
            archived_session_id,
            archived_seq_range,
        } => {
            render_compaction_summary_entry(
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
            true
        }
        TranscriptEntry::Recap { content } => {
            render_recap_card_entry(lines, code_hits, content, entry_idx, cache, ctx);
            false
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

fn render_thinking_entry(out: &mut Vec<Line<'static>>, text: &str, ctx: TranscriptCtx<'_>) {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return;
    }

    if !ctx.render.expanded && trimmed.contains('\n') {
        render_collapsed_thinking_entry(out, trimmed, ctx);
        return;
    }

    let theme = ctx.render.theme;
    push_prefixed_text(
        out,
        trimmed,
        &ctx.config.chrome.prefixes.thinking,
        theme.message.thinking_prefix,
        theme.message.thinking_body,
        ctx.inner_width,
    );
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
) {
    super::tool_call::render_tool_call(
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
    );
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
) {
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
        return;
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
        let (clamped, truncated, omitted_lines) =
            truncate_display_text(output, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
        for line in clamped.lines() {
            let clean = super::tool_call::sanitize_body_line(line);
            super::tool_call::push_gutter_line(
                out,
                Line::from(Span::styled(clean.into_owned(), body_style)),
                &gutter_ctx,
            );
        }
        if truncated {
            super::tool_call::push_truncated_notice(out, omitted_lines, &gutter_ctx);
        }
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
    }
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
) {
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
        let trimmed = summary.trim();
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
        if let Some(session_id) = archived_session_id {
            let hint = format_archive_pointer_hint(session_id, archived_seq_range);
            super::tool_call::push_gutter_line(
                out,
                Line::from(Span::styled(hint, theme.chrome.muted)),
                &gutter_ctx,
            );
        }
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
    }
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

fn format_archive_pointer_hint(session_id: &str, archived_seq_range: Option<(i64, i64)>) -> String {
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

    use super::{PreparedTranscript, TranscriptCtx, TranscriptHitTables, finish_transcript_render};
    use crate::render::hit_map::HitMap;
    use crate::style::config::TuiConfig;
    use crate::style::theme::{RenderCtx, Theme};
    use crate::test_support::buffer_text;

    #[test]
    fn finish_transcript_render_slices_past_u16_max_without_clamping() {
        let total = usize::from(u16::MAX) + 50;
        let lines: Vec<Line<'static>> = (0..total)
            .map(|idx| Line::raw(format!("transcript-row-{idx}")))
            .collect();
        let start = total - 5;
        assert!(start > usize::from(u16::MAX));

        let theme = Theme::default();
        let config = TuiConfig::default();
        let mut terminal = Terminal::new(TestBackend::new(40, 5)).expect("test terminal");
        let mut hits = HitMap::default();
        let area = Rect::new(0, 0, 40, 5);

        terminal
            .draw(|frame| {
                let prepared = PreparedTranscript {
                    area,
                    inner_height: 5,
                    ctx: TranscriptCtx {
                        render: RenderCtx {
                            width: 40,
                            theme: &theme,
                            expanded: false,
                        },
                        expand_overrides: None,
                        config: &config,
                        running_glyph: "*",
                        inner_width: 40,
                        ascii: false,
                        copy_label: None,
                        copied_label: None,
                        surface: crate::app::CodeBlockSurface::Transcript,
                        copied_block: None,
                        now: Instant::now(),
                        show_expand_hint: true,
                    },
                };
                finish_transcript_render(
                    prepared,
                    lines,
                    &TranscriptHitTables {
                        raw_spans: &[],
                        code_hits: &[],
                        raw_to_wrapped: &[0],
                    },
                    start,
                    frame,
                    &mut hits,
                );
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
