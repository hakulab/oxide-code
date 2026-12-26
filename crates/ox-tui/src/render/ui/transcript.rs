//! Transcript rendering and entry formatting.

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use ox_core::message::{
    BackgroundNotification, BackgroundTaskNotification, SubagentNotificationStatus,
};
use ox_core::plugin::TaskFinalState;
use ox_protocol::tui::TranscriptViewMode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::disclosure::{BoundedBodySpec, bound_inline_body_lines, slice_inline_head_tail};
use super::tool_call::format_duration;
use crate::app::{
    App, CodeBlockId, CodeBlockSurface, ExpandOverrides, RewindState, ScrollState, ToolCallStatus,
    TrackedEntries, TranscriptEntry, UserMessage, UserMessagePart,
};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{
    CodeBlockCopyAnchor, MarkdownCache, MarkdownOptions, RenderedMarkdown, apply_copied_feedback,
    render_inline_markdown, render_markdown_incremental_with_anchors,
};
use crate::render::transcript_cache::{
    CachedActionHit, CachedCodeBlockHit, RenderedCachedEntry, TranscriptCacheSync,
    TranscriptRenderCache, TranscriptStyleView,
};
use crate::render::wrapping::{
    WrapOptions, truncate_spans_to_width, truncate_to_width, wrap_line, wrap_owned_line,
};
use crate::style::config::{
    Density, MessagePrefix, TuiConfig, TuiGlyphsConfig, format_attachment_chip,
};
use crate::style::theme::{RenderCtx, Theme};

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

#[derive(Clone, Copy)]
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

pub(super) fn empty_transcript_prompt(command_prefix: char) -> String {
    format!("Type a prompt below and press Enter to begin ({command_prefix}help for commands).")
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

    if let Some(pill_target) = view.jump_pill_target
        && clamped_scroll > 0
        && area.height >= 2
        && area.width >= 8
    {
        render_jump_to_bottom_pill(view.scroll, pill_target, ctx, config, frame, area, hits);
    }
}

fn render_jump_to_bottom_pill(
    scroll: &ScrollState,
    target: HitTarget,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let ascii = config.glyphs.is_ascii();
    let arrow = if ascii { 'v' } else { '↓' };
    let unread_entries = scroll.unread_entries();
    let (label, style) = if unread_entries > 0 {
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
    };

    let max_pill_w = usize::from(area.width.saturating_sub(1)).max(1);
    let fitted = truncate_to_width(&label, max_pill_w, ascii);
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

pub(super) fn render_transcript(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if app.entries().is_empty() && app.hidden_turns() == 0 && config.show_welcome {
        super::welcome::render_welcome(app, ctx, config, frame, area, hits);
        return;
    }
    let slice_start = app
        .entries()
        .len()
        .saturating_sub(app.visible_entries().len());
    let show_jump_pill =
        !app.is_selecting_text() && app.overlay().is_none() && app.active_trigger().is_none();
    render_entries(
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
            jump_pill_target: show_jump_pill.then_some(HitTarget::JumpToBottom),
            pause_auto_follow: app.is_selecting_text(),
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
) -> std::cell::RefMut<'a, TranscriptRenderCache> {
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
        inner_width: width,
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

        let mut spans = vec![Span::styled(
            super::tool_call::fold_marker_prefix(chevron),
            muted,
        )];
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
        let prefix = super::tool_call::fold_marker_prefix(chevron);
        Line::from(Span::styled(
            format!("{prefix}{thinking_count} thinking {noun}"),
            muted,
        ))
    };

    wrap_owned_line(
        line,
        &WrapOptions::new(usize::from(ctx.inner_width)).hanging_indent(true),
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
    let options = WrapOptions::new(usize::from(ctx.inner_width)).hanging_indent(true);
    let mut wrapped = Vec::with_capacity(raw_lines.len());
    for line in raw_lines {
        wrapped.extend(wrap_owned_line(line, &options));
    }
    wrapped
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
        let options = WrapOptions::new(usize::from(base_ctx.inner_width)).hanging_indent(true);
        lines.extend(wrap_owned_line(tail_line, &options));
    }
    RenderedCachedEntry {
        lines,
        code_hits,
        show_all_hit,
        toggleable,
    }
}

fn render_transcript_entry(
    lines: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    entry: &TranscriptEntry,
    entry_idx: usize,
    is_selected: bool,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> (bool, Option<CachedActionHit>) {
    match entry {
        TranscriptEntry::User(message) => {
            render_user_entry(lines, message, is_selected, ctx);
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
            let rendered = render_tool_call_entry(lines, view, ctx);
            (rendered.toggleable, rendered.action)
        }
        TranscriptEntry::System(text) => {
            render_system_entry(lines, text, ctx);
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
        TranscriptEntry::BackgroundNotification { notifications } => {
            let show_all = render_background_notification_entry(
                lines,
                code_hits,
                notifications,
                entry_idx,
                cache,
                ctx,
            );
            (true, show_all)
        }
        TranscriptEntry::Recap { content } => {
            render_recap_card_entry(lines, code_hits, content, entry_idx, cache, ctx);
            (true, None)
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
    message: &UserMessage,
    selected: bool,
    ctx: TranscriptCtx<'_>,
) {
    let theme = ctx.render.theme;
    let (prefix_style, body_style, chip_style) = if selected {
        (
            theme.overlay.selected,
            theme.overlay.selected,
            theme.overlay.selected,
        )
    } else {
        (
            theme.message.user_prefix,
            theme.message.user_body,
            theme.attachment_chip_style(),
        )
    };
    let lines = build_user_message_lines(message, body_style, chip_style, &ctx.config.glyphs);
    push_prefixed_wrapped_lines(
        out,
        lines,
        &ctx.config.chrome.prefixes.user,
        prefix_style,
        ctx.inner_width,
        false,
        None,
    );
}

pub(super) fn build_user_message_lines(
    message: &UserMessage,
    body_style: Style,
    chip_style: Style,
    glyphs: &TuiGlyphsConfig,
) -> Vec<Line<'static>> {
    let multi = message.attachment_count() > 1;
    let mut lines = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut att_idx = 0usize;

    for part in message.parts() {
        match part {
            UserMessagePart::Text(text) => {
                for (idx, raw_line) in text.split('\n').enumerate() {
                    if idx > 0 {
                        lines.push(Line::from(std::mem::take(&mut current)));
                    }
                    let clean = crate::sanitize_body_line(raw_line);
                    if !clean.is_empty() {
                        current.push(Span::styled(clean.into_owned(), body_style));
                    }
                }
            }
            UserMessagePart::Attachment {
                media_type,
                filename,
            } => {
                att_idx += 1;
                let chip = format_attachment_chip(
                    media_type,
                    filename.as_deref(),
                    multi.then_some(att_idx),
                    Some(glyphs),
                );
                current.push(Span::styled(chip, chip_style));
            }
        }
    }

    lines.push(Line::from(current));
    lines
}

fn render_thinking_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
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

    let (selected, pre_omitted) = slice_inline_head_tail(trimmed.split('\n'), true);
    let mut body_lines = Vec::new();
    push_prefixed_wrapped_lines(
        &mut body_lines,
        selected.into_iter().map(|(_, raw_line)| {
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
    render_entry_markdown_with_offset(text, width, entry_idx, 0, cache, ctx)
}

fn render_entry_markdown_with_offset(
    text: &str,
    width: Option<u16>,
    entry_idx: usize,
    block_idx_offset: usize,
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
        && let Some(local_block_idx) = copied.block_idx.checked_sub(block_idx_offset)
        && let Some(label) = ctx.copied_label
    {
        apply_copied_feedback(
            &mut rendered,
            local_block_idx,
            label,
            ctx.render.theme.tool.ok,
        );
    }
    rendered
}

fn render_assistant_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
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
) -> super::tool_call::RenderedToolCall {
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

fn render_shell_entry(
    out: &mut Vec<Line<'static>>,
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    injected: bool,
    selected: bool,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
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
            let clean = crate::sanitize_body_line(line);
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
) -> Option<CachedActionHit> {
    let (selected, pre_omitted) = slice_inline_head_tail(output.lines(), true);
    let mut body_lines = Vec::new();
    for (_, line) in selected {
        let clean = crate::sanitize_body_line(line);
        super::tool_call::push_gutter_line(
            &mut body_lines,
            Line::from(Span::styled(clean.into_owned(), body_style)),
            &gutter_ctx,
        );
    }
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
    code_hits: &mut Vec<CachedCodeBlockHit>,
    view: CompactionSummaryView<'_>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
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
                .map(|line| crate::sanitize_body_line(line).into_owned())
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
    code_hits: &mut Vec<CachedCodeBlockHit>,
    view: CompactionSummaryView<'_>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    gutter_ctx: super::tool_call::GutterCtx<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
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

fn render_background_notification_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    notifications: &[BackgroundNotification],
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let tone = notification_batch_tone(notifications);
    let any_failed = tone == NotificationBatchTone::Failed;
    let icon = match tone {
        NotificationBatchTone::Failed | NotificationBatchTone::Cancelled => {
            glyphs.tool_error.as_str()
        }
        NotificationBatchTone::Ok => glyphs.tool_ok.as_str(),
    };
    let header_style = match tone {
        NotificationBatchTone::Failed => theme.tool.error,
        NotificationBatchTone::Cancelled => theme.chrome.muted,
        NotificationBatchTone::Ok => theme.tool.ok,
    };

    let (name, target, badge_text, duration) = notification_header(notifications);
    let badge_style = if any_failed {
        theme.tool.error
    } else {
        theme.chrome.muted
    };

    out.push(super::tool_call::build_header_line(
        super::tool_call::HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon,
            name: &name,
            header_style,
            target: target.as_deref(),
            target_style: theme.tool.body,
            badge: (!badge_text.is_empty()).then_some(super::tool_call::HeaderBadge::Text(
                Cow::Borrowed(&badge_text),
                badge_style,
            )),
            duration: duration.as_deref(),
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    if !ctx.render.expanded {
        return None;
    }

    let gutter_ctx = super::tool_call::GutterCtx::new(
        theme,
        marker,
        any_failed,
        ctx.inner_width,
        ctx.ascii,
        None,
    );
    render_expanded_background_notifications(
        out,
        code_hits,
        notifications,
        entry_idx,
        cache,
        gutter_ctx,
        ctx,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotificationBatchTone {
    Ok,
    Cancelled,
    Failed,
}

pub(super) fn notification_batch_tone(
    notifications: &[BackgroundNotification],
) -> NotificationBatchTone {
    if notifications.iter().any(notification_is_failed) {
        NotificationBatchTone::Failed
    } else if !notifications.is_empty() && notifications.iter().all(notification_is_cancelled) {
        NotificationBatchTone::Cancelled
    } else {
        NotificationBatchTone::Ok
    }
}

fn notification_is_failed(item: &BackgroundNotification) -> bool {
    match item {
        BackgroundNotification::Subagent(n) => n.status == SubagentNotificationStatus::Failed,
        BackgroundNotification::Task(t) => t.status == TaskFinalState::Failed,
    }
}

fn notification_is_cancelled(item: &BackgroundNotification) -> bool {
    matches!(
        item,
        BackgroundNotification::Task(t) if t.status == TaskFinalState::Cancelled
    )
}

fn notification_header(
    notifications: &[BackgroundNotification],
) -> (String, Option<String>, String, Option<String>) {
    match notifications {
        [BackgroundNotification::Subagent(single)] => {
            let name = crate::sanitize_body_line(&single.agent_name).into_owned();
            let raw_target = if single.summary.trim().is_empty() {
                single.description.as_str()
            } else {
                single.summary.as_str()
            };
            let target = (!raw_target.trim().is_empty())
                .then(|| crate::sanitize_body_line(raw_target).into_owned());
            let badge = single.status.as_str().to_owned();
            (name, target, badge, None)
        }
        [BackgroundNotification::Task(single)] => {
            let raw_name = if single.kind.trim().is_empty() {
                "task"
            } else {
                single.kind.as_str()
            };
            let name = crate::sanitize_body_line(raw_name).into_owned();
            let raw_target = crate::transcript::task_notification_label(single);
            let target = (!raw_target.trim().is_empty())
                .then(|| crate::sanitize_body_line(raw_target).into_owned());
            let badge = single.status_label();
            let duration = single
                .duration_ms
                .and_then(|ms| super::tool_call::format_duration(Duration::from_millis(ms)));
            (name, target, badge, duration)
        }
        many => {
            let header_name = notification_group_label(many);
            let names: Vec<String> = many.iter().map(notification_short_name).collect();
            let target = (!names.is_empty()).then(|| names.join(", "));
            let failed_count = many.iter().filter(|n| notification_is_failed(n)).count();
            let cancelled_count = many.iter().filter(|n| notification_is_cancelled(n)).count();
            let ok_count = many
                .len()
                .saturating_sub(failed_count.saturating_add(cancelled_count));
            let mut parts = Vec::with_capacity(3);
            if failed_count > 0 {
                parts.push(format!("{failed_count} failed"));
            }
            if cancelled_count > 0 {
                parts.push(format!("{cancelled_count} cancelled"));
            }
            if ok_count > 0 {
                parts.push(format!("{ok_count} completed"));
            }
            (header_name.to_owned(), target, parts.join(", "), None)
        }
    }
}

pub(super) fn notification_group_label(items: &[BackgroundNotification]) -> &'static str {
    if items
        .iter()
        .all(|item| matches!(item, BackgroundNotification::Subagent(_)))
    {
        "Subagents"
    } else if items
        .iter()
        .all(|item| matches!(item, BackgroundNotification::Task(_)))
    {
        "Background tasks"
    } else {
        "Background"
    }
}

fn notification_short_name(item: &BackgroundNotification) -> String {
    match item {
        BackgroundNotification::Subagent(n) => {
            crate::sanitize_body_line(&n.agent_name).into_owned()
        }
        BackgroundNotification::Task(t) => {
            let raw = crate::transcript::task_notification_label(t);
            crate::sanitize_body_line(raw).into_owned()
        }
    }
}

fn render_expanded_background_notifications(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    notifications: &[BackgroundNotification],
    entry_idx: usize,
    cache: &mut MarkdownCache,
    gutter_ctx: super::tool_call::GutterCtx<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let theme = ctx.render.theme;
    let mut body_lines = Vec::new();
    let mut body_code_hits = Vec::new();
    let mut code_block_offset = 0usize;
    let is_batched = notifications.len() > 1;
    let body_width = u16::try_from(gutter_ctx.body_width).unwrap_or(u16::MAX);
    let mut item_cache = MarkdownCache::new();

    _ = push_background_notification_body(
        &mut body_lines,
        notifications,
        &gutter_ctx,
        None,
        |dst, trimmed| {
            let active_cache = if is_batched {
                item_cache.clear();
                &mut item_cache
            } else {
                &mut *cache
            };
            let rendered = render_entry_markdown_with_offset(
                trimmed,
                (body_width > 0).then_some(body_width),
                entry_idx,
                code_block_offset,
                active_cache,
                ctx,
            );
            let block_count = rendered
                .copy_anchors
                .iter()
                .map(|anchor| anchor.block_idx + 1)
                .max()
                .unwrap_or(0);
            push_gutter_markdown_lines_with_offset(
                dst,
                rendered,
                &gutter_ctx,
                ctx.surface,
                entry_idx,
                code_block_offset,
                &mut body_code_hits,
            );
            code_block_offset += block_count;
            0
        },
    );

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
            theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    );
    code_hits.extend(body_code_hits);
    action
}

/// Renders a batch of background notifications into `out`, stopping emission once `max_lines` is
/// reached and returning the count of omitted lines across all remaining items.
pub(super) fn push_background_notification_body(
    out: &mut Vec<Line<'static>>,
    notifications: &[BackgroundNotification],
    gutter_ctx: &super::tool_call::GutterCtx<'_>,
    max_lines: Option<usize>,
    mut push_markdown: impl FnMut(&mut Vec<Line<'static>>, &str) -> usize,
) -> usize {
    let theme = gutter_ctx.theme;
    let is_batched = notifications.len() > 1;
    let mut omitted = 0usize;

    for (idx, item) in notifications.iter().enumerate() {
        if let Some(limit) = max_lines
            && out.len() >= limit
        {
            omitted = omitted.saturating_add(estimate_notification_lines(item, theme));
            continue;
        }
        if idx > 0 {
            if gutter_ctx.gutter.content.is_empty() {
                out.push(Line::default());
            } else {
                out.push(Line::from(gutter_ctx.gutter.clone()));
            }
        }
        if is_batched {
            if let Some(limit) = max_lines
                && out.len() >= limit
            {
                omitted = omitted.saturating_add(estimate_notification_lines(item, theme));
                continue;
            }
            super::tool_call::push_gutter_line(
                out,
                background_notification_subheader(item, theme),
                gutter_ctx,
            );
        }

        match item {
            BackgroundNotification::Subagent(subagent) => match subagent.status {
                SubagentNotificationStatus::Completed => {
                    let trimmed = subagent.detail.trim();
                    if trimmed.is_empty() {
                        if max_lines.is_some_and(|limit| out.len() >= limit) {
                            omitted = omitted.saturating_add(1);
                        } else {
                            super::tool_call::push_gutter_line(
                                out,
                                Line::from(Span::styled("(no text output)", theme.chrome.muted)),
                                gutter_ctx,
                            );
                        }
                    } else {
                        omitted = omitted.saturating_add(push_markdown(out, trimmed));
                    }
                }
                SubagentNotificationStatus::Failed => {
                    let text = crate::transcript::subagent_notification_body(subagent);
                    if text.trim().is_empty() {
                        if max_lines.is_some_and(|limit| out.len() >= limit) {
                            omitted = omitted.saturating_add(1);
                        } else {
                            super::tool_call::push_gutter_line(
                                out,
                                Line::from(Span::styled("(no error detail)", theme.chrome.muted)),
                                gutter_ctx,
                            );
                        }
                    } else {
                        let mut lines = text.lines();
                        for raw_line in lines.by_ref() {
                            if let Some(limit) = max_lines
                                && out.len() >= limit
                            {
                                omitted = omitted.saturating_add(1 + lines.count());
                                break;
                            }
                            let clean = crate::sanitize_body_line(raw_line);
                            super::tool_call::push_gutter_line(
                                out,
                                Line::from(Span::styled(clean.into_owned(), theme.tool.error)),
                                gutter_ctx,
                            );
                        }
                    }
                }
            },
            BackgroundNotification::Task(task) => {
                let mut lines = task_notification_lines(task, theme);
                for line in lines.by_ref() {
                    if let Some(limit) = max_lines
                        && out.len() >= limit
                    {
                        omitted = omitted.saturating_add(1 + lines.count());
                        break;
                    }
                    super::tool_call::push_gutter_line(out, line, gutter_ctx);
                }
            }
        }
    }

    omitted
}

fn estimate_notification_lines(item: &BackgroundNotification, theme: &Theme) -> usize {
    match item {
        BackgroundNotification::Subagent(subagent) => match subagent.status {
            SubagentNotificationStatus::Completed => subagent.detail.trim().lines().count().max(1),
            SubagentNotificationStatus::Failed => {
                crate::transcript::subagent_notification_body(subagent)
                    .lines()
                    .count()
                    .max(1)
            }
        },
        BackgroundNotification::Task(task) => task_notification_lines(task, theme).count().max(1),
    }
}

pub(super) fn background_notification_subheader(
    item: &BackgroundNotification,
    theme: &Theme,
) -> Line<'static> {
    let style = if notification_is_failed(item) {
        theme.tool.error
    } else if notification_is_cancelled(item) {
        theme.chrome.muted
    } else {
        theme.tool.ok
    };
    Line::from(Span::styled(notification_label(item), style))
}

pub(super) fn notification_label(item: &BackgroundNotification) -> String {
    let name = notification_short_name(item);
    let badge = match item {
        BackgroundNotification::Subagent(agent) => agent.status.as_str().to_owned(),
        BackgroundNotification::Task(task) => task.status_label(),
    };
    format!("{name} ({badge})")
}

pub(super) fn task_notification_lines<'a>(
    task: &'a BackgroundTaskNotification,
    theme: &Theme,
) -> impl Iterator<Item = Line<'static>> + 'a {
    let failed = task.status == TaskFinalState::Failed;
    let style = if failed {
        theme.tool.error
    } else {
        theme.tool.body
    };
    let detail = task.detail.trim_end();
    let path = crate::transcript::task_notification_output_path(task);
    let footer = if let Some(path) = path {
        let clean = crate::sanitize_body_line(path);
        Some(format!("Output log: {clean}"))
    } else if detail.is_empty() {
        Some(
            if failed {
                "(no error detail)"
            } else {
                "(no output)"
            }
            .to_owned(),
        )
    } else {
        None
    };
    let footer = footer.map(|text| Line::from(Span::styled(text, theme.chrome.muted)));
    detail
        .lines()
        .map(move |line| {
            let clean = crate::sanitize_body_line(line);
            Line::from(Span::styled(clean.into_owned(), style))
        })
        .chain(footer)
}

fn render_recap_card_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    content: &str,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };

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

    if !ctx.render.expanded {
        return;
    }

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
    code_hits: &mut Vec<CachedCodeBlockHit>,
) {
    push_gutter_markdown_lines_with_offset(
        out, rendered, gutter_ctx, surface, entry_idx, 0, code_hits,
    );
}

fn push_gutter_markdown_lines_with_offset(
    out: &mut Vec<Line<'static>>,
    rendered: RenderedMarkdown,
    gutter_ctx: &super::tool_call::GutterCtx<'_>,
    surface: CodeBlockSurface,
    entry_idx: usize,
    block_idx_offset: usize,
    code_hits: &mut Vec<CachedCodeBlockHit>,
) {
    let gutter_w = gutter_ctx.gutter.content.width();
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
                    surface,
                    entry_idx,
                    block_idx: block_idx_offset + anchor.block_idx,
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
    let clean_id = crate::sanitize_body_line(session_id);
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
    &'a mut Vec<CachedCodeBlockHit>,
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
        let row = out.len();
        if let Some((copy_anchors, surface, entry_idx, code_hits)) = anchors.as_mut() {
            let indent_w = if idx == 0 { first_width } else { cont_width };
            while let Some(anchor) = copy_anchors.get(anchor_idx) {
                if anchor.line_idx != idx {
                    break;
                }
                code_hits.push(CachedCodeBlockHit {
                    row,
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

    use ox_protocol::tui::TranscriptViewMode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::text::Line;
    use ratatui::widgets::Paragraph;

    use crate::app::{ExpandOverrides, TrackedEntries, TranscriptEntry};
    use crate::render::hit_map::HitMap;
    use crate::render::transcript_cache::{
        RenderedCachedEntry, TranscriptCacheSync, TranscriptRenderCache, TranscriptStyleView,
    };
    use crate::style::config::{Density, TuiConfig};
    use crate::style::theme::Theme;
    use crate::test_support::buffer_text;

    #[test]
    fn transcript_render_cache_slices_past_u16_max_without_clamping() {
        let total = usize::from(u16::MAX) + 50;
        let entries = TrackedEntries::from_vec(vec![TranscriptEntry::System("synthetic".into())]);
        let theme = Theme::default();
        let config = TuiConfig::default();
        let style = TranscriptStyleView {
            width: 40,
            density: Density::Normal,
            prefixes: &config.chrome.prefixes,
            glyphs: &config.glyphs,
            theme: &theme,
            copy_buttons: false,
        };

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
            |_, _| Vec::new(),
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
