//! Semantic renderer for tool call transcript entries and structured generic fallbacks.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::time::{Duration, Instant};

use ox_core::tools::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay,
    sanitize_single_line, truncate_display_text,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use crate::app::ToolCallStatus;
use crate::render::highlight::HighlightState;
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_line, wrap_owned_line};
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::{RenderCtx, Theme};

/// Maximum number of JSON object keys included in a fallback argument summary.
const MAX_FALLBACK_SUMMARY_KEYS: usize = 3;

/// Maximum display width for a preview considered short enough to keep intact over a long summary.
const SHORT_PREVIEW_MAX_COLS: usize = 24;

/// Minimum display width reserved for a truncated summary when sharing space with a preview.
const MIN_SUMMARY_COLS: usize = 4;

/// Minimum display width reserved for a truncated preview when sharing space with a summary.
const MIN_PREVIEW_COLS: usize = 4;

/// Maximum column width for aligned key labels in `Fields` blocks.
const MAX_FIELD_KEY_COLS: usize = 24;

/// Borrowed view of a [`crate::app::TranscriptEntry::ToolCall`] passed to [`render_tool_call`].
#[derive(Clone, Copy)]
pub(super) struct ToolCallView<'a> {
    pub(super) name: &'a str,
    pub(super) arguments: &'a str,
    pub(super) summary: Option<&'a str>,
    pub(super) status: &'a ToolCallStatus,
    pub(super) display: Option<&'a ToolDisplay>,
    pub(super) started_at: Option<Instant>,
    pub(super) duration: Option<Duration>,
}

/// Rendering context needed to lay out a tool call entry.
#[derive(Clone, Copy)]
pub(super) struct ToolCallCtx<'a> {
    pub(super) render: RenderCtx<'a>,
    pub(super) glyphs: &'a TuiGlyphsConfig,
    pub(super) running_glyph: &'a str,
    pub(super) inner_width: u16,
    pub(super) ascii: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DiffStats {
    pub(super) additions: Option<usize>,
    pub(super) deletions: Option<usize>,
}

impl DiffStats {
    fn plain_text(self) -> String {
        match (self.additions, self.deletions) {
            (Some(a), Some(d)) => format!("+{a} -{d}"),
            (Some(a), None) => format!("+{a}"),
            (None, Some(d)) => format!("-{d}"),
            (None, None) => String::new(),
        }
    }

    fn width(self) -> usize {
        self.plain_text().width()
    }

    fn push_spans(self, spans: &mut Vec<Span<'static>>, theme: &Theme) {
        let mut emitted = false;
        if let Some(a) = self.additions {
            spans.push(Span::styled(format!("+{a}"), fg_only(theme.diff.added)));
            emitted = true;
        }
        if let Some(d) = self.deletions {
            if emitted {
                spans.push(Span::styled(" ", theme.chrome.muted));
            }
            spans.push(Span::styled(format!("-{d}"), fg_only(theme.diff.removed)));
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct HeaderParts<'a> {
    pub(super) marker: &'a str,
    pub(super) marker_style: Style,
    pub(super) icon: &'a str,
    pub(super) name: &'a str,
    pub(super) header_style: Style,
    pub(super) summary: Option<&'a str>,
    pub(super) summary_style: Style,
    pub(super) diff_stats: Option<DiffStats>,
    pub(super) preview: Option<(&'a str, Style)>,
    pub(super) duration: Option<&'a str>,
}

pub(super) struct GutterCtx<'a> {
    pub(super) theme: &'a Theme,
    pub(super) gutter: Span<'static>,
    pub(super) width: usize,
    pub(super) body_width: usize,
    pub(super) ascii: bool,
}

impl<'a> GutterCtx<'a> {
    pub(super) fn new(
        theme: &'a Theme,
        marker: &str,
        is_error: bool,
        inner_width: u16,
        ascii: bool,
        style_override: Option<Style>,
    ) -> Self {
        let rail = if ascii { '|' } else { '│' };
        let icon_col = marker.width() + 2;
        let gutter_str = format!("{}{rail} ", " ".repeat(icon_col));
        let gutter_width = gutter_str.width();
        let width = usize::from(inner_width);
        let style = style_override.unwrap_or_else(|| rail_style(is_error, theme));
        Self {
            theme,
            gutter: Span::styled(gutter_str, style),
            width,
            body_width: width.saturating_sub(gutter_width),
            ascii,
        }
    }
}

/// Renders a tool call header and, when expanded, its semantic display blocks or structured
/// generic fallback into `out`.
pub(super) fn render_tool_call(
    out: &mut Vec<Line<'static>>,
    call: ToolCallView<'_>,
    ctx: ToolCallCtx<'_>,
) {
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        ctx.glyphs.tool_expanded.as_str()
    } else {
        ctx.glyphs.tool_collapsed.as_str()
    };
    let (icon, header_style) = match call.status {
        ToolCallStatus::Running => (ctx.running_glyph, theme.tool.running),
        ToolCallStatus::Ok(_) => (ctx.glyphs.tool_ok.as_str(), theme.tool.ok),
        ToolCallStatus::Error(_) => (ctx.glyphs.tool_error.as_str(), theme.tool.error),
    };

    let summary = effective_summary(call);
    let diff_stats = collect_diff_stats(call.display);
    let preview = effective_preview(call, diff_stats, theme);
    let duration = effective_duration(call);
    let width = usize::from(ctx.inner_width);

    out.push(build_header_line(
        HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon,
            name: call.name,
            header_style,
            summary: summary.as_deref(),
            summary_style: theme.tool.body,
            diff_stats,
            preview: preview
                .as_ref()
                .map(|(text, style)| (text.as_str(), *style)),
            duration: duration.as_deref(),
        },
        theme,
        width,
        ctx.ascii,
    ));

    if !ctx.render.expanded {
        render_collapsed_error_excerpt(out, call, marker, width, theme, ctx.ascii);
        return;
    }

    let is_error = matches!(call.status, ToolCallStatus::Error(_));
    let gutter_ctx = GutterCtx::new(theme, marker, is_error, ctx.inner_width, ctx.ascii, None);

    if let Some(display) = call.display {
        let emitted = render_display_blocks(out, &display.blocks, summary.as_deref(), &gutter_ctx);
        if !emitted {
            render_metadata_only_fallback(out, call, &gutter_ctx);
        }
    } else {
        render_structured_fallback(out, call, &gutter_ctx);
    }
}

/// Returns the vertical rail style for tool and shell body gutters.
pub(super) const fn rail_style(is_error: bool, theme: &Theme) -> Style {
    if is_error {
        theme.tool.error
    } else {
        theme.chrome.border
    }
}

/// Expands horizontal tabs to four spaces so wrapping and highlighting use consistent widths.
pub(super) fn expand_tabs(line: &str) -> Cow<'_, str> {
    if line.contains('\t') {
        Cow::Owned(line.replace('\t', "    "))
    } else {
        Cow::Borrowed(line)
    }
}

/// Strips ANSI CSI / OSC escape sequences, stray `\r`, and C0 / C1 control characters while
/// preserving tabs for subsequent expansion.
pub(super) fn strip_ansi_and_controls(line: &str) -> Cow<'_, str> {
    if line.chars().all(|c| !c.is_control() || c == '\t') {
        return Cow::Borrowed(line);
    }

    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC '[' parameter / intermediate bytes until 0x40..=0x7E
                Some('[') => {
                    _ = chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ']' payload terminated by BEL or ST (ESC '\')
                Some(']') => {
                    _ = chars.next();
                    let mut prev_esc = false;
                    for next in chars.by_ref() {
                        if next == '\x07' || (prev_esc && next == '\\') {
                            break;
                        }
                        prev_esc = next == '\x1b';
                    }
                }
                // Character set designation: ESC ( / ) / * / + followed by one byte
                Some('(' | ')' | '*' | '+') => {
                    _ = chars.next();
                    _ = chars.next();
                }
                // Standard two-byte escape sequence
                Some(_) => {
                    _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Strips ANSI escapes and control characters, then expands tabs to four spaces.
pub(super) fn sanitize_body_line(line: &str) -> Cow<'_, str> {
    match strip_ansi_and_controls(line) {
        Cow::Borrowed(clean) => expand_tabs(clean),
        Cow::Owned(clean) => {
            if clean.contains('\t') {
                Cow::Owned(clean.replace('\t', "    "))
            } else {
                Cow::Owned(clean)
            }
        }
    }
}

/// Formats a duration of at least one second as a compact human-readable label.
pub(super) fn format_duration(duration: Duration) -> Option<String> {
    let secs = duration.as_secs();
    if secs < 1 {
        return None;
    }
    if secs < 60 {
        let tenths = duration.subsec_millis() / 100;
        return Some(format!("{secs}.{tenths}s"));
    }
    if secs < 3600 {
        return Some(format!("{}m {}s", secs / 60, secs % 60));
    }
    Some(format!("{}h {}m", secs / 3600, (secs % 3600) / 60))
}

fn effective_duration(call: ToolCallView<'_>) -> Option<String> {
    match call.status {
        ToolCallStatus::Running => call
            .started_at
            .and_then(|started| format_duration(started.elapsed())),
        ToolCallStatus::Ok(_) | ToolCallStatus::Error(_) => call.duration.and_then(format_duration),
    }
}

fn collect_diff_stats(display: Option<&ToolDisplay>) -> Option<DiffStats> {
    let blocks = &display?.blocks;
    let mut additions: Option<usize> = None;
    let mut deletions: Option<usize> = None;

    for block in blocks {
        if let DisplayBlock::Diff {
            additions: add,
            deletions: del,
            ..
        } = block
        {
            if let Some(a) = add {
                additions = Some(additions.unwrap_or(0).saturating_add(*a));
            }
            if let Some(d) = del {
                deletions = Some(deletions.unwrap_or(0).saturating_add(*d));
            }
        }
    }

    (additions.is_some() || deletions.is_some()).then_some(DiffStats {
        additions,
        deletions,
    })
}

fn fg_only(style: Style) -> Style {
    style
        .fg
        .map_or_else(Style::default, |fg| Style::default().fg(fg))
}

fn effective_summary(call: ToolCallView<'_>) -> Option<String> {
    call.display
        .and_then(|d| d.summary.as_deref())
        .and_then(sanitize_single_line)
        .or_else(|| call.summary.and_then(sanitize_single_line))
        .or_else(|| fallback_args_summary(call.arguments))
}

fn effective_preview(
    call: ToolCallView<'_>,
    diff_stats: Option<DiffStats>,
    theme: &Theme,
) -> Option<(String, Style)> {
    let (empty_fallback, style, raw) = match call.status {
        ToolCallStatus::Running => return None,
        ToolCallStatus::Ok(output) => ("ok", theme.chrome.muted, output.as_str()),
        ToolCallStatus::Error(err) => ("error", theme.tool.error, err.as_str()),
    };

    let explicit = call
        .display
        .and_then(|d| d.preview.as_deref())
        .and_then(sanitize_single_line);

    if let Some(stats) = diff_stats {
        let stats_text = stats.plain_text();
        match explicit {
            Some(ref text) if text == &stats_text => return None,
            None if matches!(call.status, ToolCallStatus::Ok(_)) => return None,
            _ => {}
        }
    }

    let text = explicit.unwrap_or_else(|| first_line_preview(raw, empty_fallback));
    Some((text, style))
}

fn first_line_preview(text: &str, empty_fallback: &str) -> String {
    let first = text.lines().next().unwrap_or_default();
    let stripped = strip_ansi_and_controls(first);
    sanitize_single_line(&stripped).unwrap_or_else(|| empty_fallback.to_owned())
}

fn render_collapsed_error_excerpt(
    out: &mut Vec<Line<'static>>,
    call: ToolCallView<'_>,
    marker: &str,
    width: usize,
    theme: &Theme,
    ascii: bool,
) {
    let ToolCallStatus::Error(err) = call.status else {
        return;
    };

    let excerpt = first_non_empty_sanitized_line(err).or_else(|| {
        call.display.and_then(|display| {
            display.blocks.iter().find_map(|block| match block {
                DisplayBlock::Text {
                    content,
                    is_error: true,
                    ..
                } => first_non_empty_sanitized_line(content),
                _ => None,
            })
        })
    });
    let Some(excerpt) = excerpt else {
        return;
    };

    let icon_col = marker.width() + 2;
    let branch = if ascii { "`- " } else { "└ " };
    let prefix_w = icon_col + branch.width();
    if width <= prefix_w {
        return;
    }

    let fitted = truncate_to_width(&excerpt, width - prefix_w, ascii);
    out.push(Line::from(vec![
        Span::raw(" ".repeat(icon_col)),
        Span::styled(format!("{branch}{fitted}"), theme.tool.error),
    ]));
}

fn first_non_empty_sanitized_line(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let stripped = strip_ansi_and_controls(line);
        sanitize_single_line(&stripped)
    })
}

pub(super) fn build_header_line(
    parts: HeaderParts<'_>,
    theme: &Theme,
    width: usize,
    ascii: bool,
) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }

    let marker_str = format!("{}  ", parts.marker);
    let marker_w = marker_str.width();
    if marker_w >= width {
        return Line::from(Span::styled(
            truncate_to_width(parts.marker, width, ascii),
            parts.marker_style,
        ));
    }

    let after_marker = width - marker_w;
    let icon_prefix = format!("{} ", parts.icon);
    let icon_prefix_w = icon_prefix.width();
    let name_w = parts.name.width();
    let title_w = icon_prefix_w + name_w;
    let name_style = parts.header_style.add_modifier(Modifier::BOLD);

    if title_w >= after_marker {
        if icon_prefix_w < after_marker {
            return Line::from(vec![
                Span::styled(marker_str, parts.marker_style),
                Span::styled(icon_prefix, parts.header_style),
                Span::styled(
                    truncate_to_width(parts.name, after_marker - icon_prefix_w, ascii),
                    name_style,
                ),
            ]);
        }
        let full_title = format!("{icon_prefix}{}", parts.name);
        return Line::from(vec![
            Span::styled(marker_str, parts.marker_style),
            Span::styled(
                truncate_to_width(&full_title, after_marker, ascii),
                parts.header_style,
            ),
        ]);
    }

    let mut spans = vec![
        Span::styled(marker_str, parts.marker_style),
        Span::styled(icon_prefix, parts.header_style),
        Span::styled(parts.name.to_owned(), name_style),
    ];
    let mut remaining = after_marker - title_w;

    let dur_cost = parts.duration.map_or(0, |d| 2 + d.width());
    let stats_cost = parts.diff_stats.map_or(0, |s| 2 + s.width());
    let min_summary_cost = if parts.summary.is_some() {
        1 + MIN_SUMMARY_COLS
    } else {
        0
    };

    let include_duration = dur_cost > 0 && remaining >= dur_cost + min_summary_cost.max(stats_cost);
    if include_duration {
        remaining -= dur_cost;
    }

    let include_stats = stats_cost > 0 && remaining >= stats_cost + min_summary_cost;
    if include_stats {
        remaining -= stats_cost;
    }

    push_summary_and_preview(&mut spans, parts, remaining, ascii);

    if include_stats && let Some(stats) = parts.diff_stats {
        spans.push(Span::styled("  ", theme.chrome.muted));
        stats.push_spans(&mut spans, theme);
    }

    if include_duration && let Some(duration) = parts.duration {
        spans.push(Span::styled(format!("  {duration}"), theme.chrome.muted));
    }

    Line::from(spans)
}

fn push_summary_and_preview(
    spans: &mut Vec<Span<'static>>,
    parts: HeaderParts<'_>,
    remaining: usize,
    ascii: bool,
) {
    match (parts.summary, parts.preview) {
        (None, None) => {}
        (Some(summary), None) => {
            if remaining >= 2 {
                let fitted = truncate_to_width(summary, remaining - 1, ascii);
                spans.push(Span::styled(format!(" {fitted}"), parts.summary_style));
            }
        }
        (None, Some((preview, preview_style))) => {
            if remaining >= 3 {
                let fitted = truncate_to_width(preview, remaining - 2, ascii);
                spans.push(Span::styled(format!("  {fitted}"), preview_style));
            }
        }
        (Some(summary), Some((preview, preview_style))) => {
            let summary_w = summary.width();
            let preview_w = preview.width();
            if 1 + summary_w + 2 + preview_w <= remaining {
                spans.push(Span::styled(format!(" {summary}"), parts.summary_style));
                spans.push(Span::styled(format!("  {preview}"), preview_style));
            } else if preview_w <= SHORT_PREVIEW_MAX_COLS
                && 1 + MIN_SUMMARY_COLS + 2 + preview_w <= remaining
            {
                let summary_budget = remaining - 3 - preview_w;
                let fitted_summary = truncate_to_width(summary, summary_budget, ascii);
                spans.push(Span::styled(
                    format!(" {fitted_summary}"),
                    parts.summary_style,
                ));
                spans.push(Span::styled(format!("  {preview}"), preview_style));
            } else if remaining >= 1 + MIN_SUMMARY_COLS + 2 + MIN_PREVIEW_COLS {
                let avail = remaining - 3;
                let preview_budget = preview_w
                    .min((avail / 3).max(MIN_PREVIEW_COLS))
                    .min(avail - MIN_SUMMARY_COLS);
                let summary_budget = avail - preview_budget;
                let fitted_summary = truncate_to_width(summary, summary_budget, ascii);
                let fitted_preview = truncate_to_width(preview, preview_budget, ascii);
                spans.push(Span::styled(
                    format!(" {fitted_summary}"),
                    parts.summary_style,
                ));
                spans.push(Span::styled(format!("  {fitted_preview}"), preview_style));
            } else if remaining >= 2 {
                let fitted = truncate_to_width(summary, remaining - 1, ascii);
                spans.push(Span::styled(format!(" {fitted}"), parts.summary_style));
            }
        }
    }
}

/// Formats raw tool arguments into a compact single-line summary for collapsed headers.
pub(super) fn fallback_args_summary(arguments: &str) -> Option<String> {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return None;
    }

    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => {
            if map.is_empty() {
                return None;
            }
            let parts: Vec<String> = map
                .iter()
                .take(MAX_FALLBACK_SUMMARY_KEYS)
                .map(|(k, v)| format!("{k}={}", format_compact_json_value(v)))
                .collect();
            sanitize_single_line(&parts.join(" "))
        }
        Ok(_) | Err(_) => sanitize_single_line(trimmed),
    }
}

fn format_compact_json_value(value: &Value) -> String {
    match value {
        Value::String(s) => match sanitize_single_line(s) {
            None => "\"\"".to_owned(),
            Some(clean) if clean.contains(' ') => format!("\"{clean}\""),
            Some(clean) => clean,
        },
        Value::Array(items) => format!("[{}]", items.len()),
        Value::Object(map) => format!("{{{}}}", map.len()),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Null => "null".to_owned(),
    }
}

fn format_field_json_value(value: &Value) -> String {
    match value {
        Value::String(s) => sanitize_single_line(s).unwrap_or_default(),
        other => other.to_string(),
    }
}

fn render_display_blocks(
    out: &mut Vec<Line<'static>>,
    blocks: &[DisplayBlock],
    tool_summary: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
) -> bool {
    let mut emitted_any = false;
    for block in blocks {
        if is_block_empty(block, tool_summary) {
            continue;
        }
        if emitted_any {
            out.push(Line::from(gutter_ctx.gutter.clone()));
        }
        match block {
            DisplayBlock::Code {
                lang,
                title,
                start_line,
                content,
                truncated,
                omitted_lines,
            } => render_code_block(
                out,
                lang.as_deref(),
                title.as_deref(),
                *start_line,
                content,
                *truncated,
                *omitted_lines,
                gutter_ctx,
            ),
            DisplayBlock::Diff {
                path,
                lang,
                additions,
                deletions,
                content,
                truncated,
                omitted_lines,
            } => render_diff_block(
                out,
                path.as_deref(),
                lang.as_deref(),
                *additions,
                *deletions,
                content,
                *truncated,
                *omitted_lines,
                tool_summary,
                gutter_ctx,
            ),
            DisplayBlock::Markdown {
                title,
                content,
                truncated,
                omitted_lines,
            } => render_markdown_block(
                out,
                title.as_deref(),
                content,
                *truncated,
                *omitted_lines,
                gutter_ctx,
            ),
            DisplayBlock::Fields { title, fields } => {
                render_fields_block(out, title.as_deref(), fields, gutter_ctx);
            }
            DisplayBlock::Text {
                title,
                content,
                is_error,
                truncated,
                omitted_lines,
            } => render_text_block(
                out,
                title.as_deref(),
                content,
                *is_error,
                *truncated,
                *omitted_lines,
                gutter_ctx,
            ),
        }
        emitted_any = true;
    }
    emitted_any
}

fn is_block_empty(block: &DisplayBlock, tool_summary: Option<&str>) -> bool {
    match block {
        DisplayBlock::Code {
            title,
            content,
            truncated,
            ..
        }
        | DisplayBlock::Text {
            title,
            content,
            truncated,
            ..
        } => !has_non_empty(title.as_deref()) && content.is_empty() && !truncated,
        DisplayBlock::Diff {
            path,
            content,
            truncated,
            ..
        } => {
            let shows_path = path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some_and(|p| Some(p) != tool_summary.map(str::trim));
            !shows_path && content.is_empty() && !truncated
        }
        DisplayBlock::Markdown {
            title,
            content,
            truncated,
            ..
        } => !has_non_empty(title.as_deref()) && content.trim().is_empty() && !truncated,
        DisplayBlock::Fields { title, fields } => {
            !has_non_empty(title.as_deref()) && fields.is_empty()
        }
    }
}

fn has_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|s| !s.trim().is_empty())
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps DisplayBlock::Code fields directly with rendering context"
)]
fn render_code_block(
    out: &mut Vec<Line<'static>>,
    lang: Option<&str>,
    title: Option<&str>,
    start_line: Option<usize>,
    content: &str,
    truncated: bool,
    omitted_lines: Option<usize>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let title = title.map(str::trim).filter(|s| !s.is_empty());
    let lang = lang.map(str::trim).filter(|s| !s.is_empty());

    if let Some(t) = title {
        let mut header_spans = vec![Span::styled(t.to_owned(), gutter_ctx.theme.chrome.muted)];
        if let Some(l) = lang {
            header_spans.push(Span::styled("  ", gutter_ctx.theme.chrome.muted));
            header_spans.push(Span::styled(
                l.to_owned(),
                gutter_ctx.theme.markdown.code_fence,
            ));
        }
        push_gutter_line(out, Line::from(header_spans), gutter_ctx);
    }

    let mut highlighter = lang.map_or_else(HighlightState::default, HighlightState::for_lang);
    let raw_lines: Vec<&str> = content.lines().collect();

    if let Some(start) = start_line {
        let max_line_no = start.saturating_add(raw_lines.len().saturating_sub(1));
        let num_w = digit_width(max_line_no);
        let sep = if gutter_ctx.ascii { "| " } else { "│ " };
        let prefix_w = num_w + 1 + sep.width();
        let cont_prefix = Span::styled(
            format!("{} {sep}", " ".repeat(num_w)),
            gutter_ctx.theme.chrome.muted,
        );
        let fits_gutter_and_num = gutter_ctx.body_width > prefix_w;

        for (idx, raw_line) in raw_lines.into_iter().enumerate() {
            let line_no = start.saturating_add(idx);
            let num_prefix = Span::styled(
                format!("{line_no:>num_w$} {sep}"),
                gutter_ctx.theme.chrome.muted,
            );
            let expanded = expand_tabs(raw_line);
            let code_spans = highlighter.highlight_line(&expanded, gutter_ctx.theme);
            if fits_gutter_and_num {
                let options = WrapOptions::new(gutter_ctx.width)
                    .initial_indent(vec![gutter_ctx.gutter.clone(), num_prefix])
                    .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont_prefix.clone()]);
                out.extend(wrap_owned_line(Line::from(code_spans), &options));
            } else {
                let mut spans = Vec::with_capacity(code_spans.len() + 1);
                spans.push(num_prefix);
                spans.extend(code_spans);
                push_gutter_line(out, Line::from(spans), gutter_ctx);
            }
        }
    } else {
        for raw_line in raw_lines {
            let expanded = expand_tabs(raw_line);
            let code_spans = highlighter.highlight_line(&expanded, gutter_ctx.theme);
            push_gutter_line(out, Line::from(code_spans), gutter_ctx);
        }
    }

    if truncated {
        push_truncated_notice(out, omitted_lines, gutter_ctx);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffLineKind {
    Added,
    Removed,
    Context,
    Meta,
}

struct DiffLine<'a> {
    kind: DiffLineKind,
    old_no: Option<usize>,
    new_no: Option<usize>,
    text: &'a str,
}

struct DiffHunk<'a> {
    lines: Vec<DiffLine<'a>>,
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

fn parse_unified_hunks(content: &str) -> Vec<DiffHunk<'_>> {
    let mut hunks = Vec::new();
    let mut current: Option<(DiffHunk<'_>, usize, usize)> = None;

    for line in content.lines() {
        if let Some((old_start, new_start)) = parse_hunk_header(line) {
            if let Some((hunk, _, _)) = current.take() {
                hunks.push(hunk);
            }
            current = Some((DiffHunk { lines: Vec::new() }, old_start, new_start));
            continue;
        }

        let Some((hunk, old_no, new_no)) = current.as_mut() else {
            continue;
        };

        if let Some(added) = line.strip_prefix('+') {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Added,
                old_no: None,
                new_no: Some(*new_no),
                text: added,
            });
            *new_no = new_no.saturating_add(1);
        } else if let Some(removed) = line.strip_prefix('-') {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_no: Some(*old_no),
                new_no: None,
                text: removed,
            });
            *old_no = old_no.saturating_add(1);
        } else if let Some(ctx) = line.strip_prefix(' ') {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_no: Some(*old_no),
                new_no: Some(*new_no),
                text: ctx,
            });
            *old_no = old_no.saturating_add(1);
            *new_no = new_no.saturating_add(1);
        } else if line.is_empty() {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_no: Some(*old_no),
                new_no: Some(*new_no),
                text: "",
            });
            *old_no = old_no.saturating_add(1);
            *new_no = new_no.saturating_add(1);
        } else {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Meta,
                old_no: None,
                new_no: None,
                text: line,
            });
        }
    }

    if let Some((hunk, _, _)) = current {
        hunks.push(hunk);
    }

    hunks
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps DisplayBlock::Diff fields directly with rendering context"
)]
fn render_diff_block(
    out: &mut Vec<Line<'static>>,
    path: Option<&str>,
    lang: Option<&str>,
    additions: Option<usize>,
    deletions: Option<usize>,
    content: &str,
    truncated: bool,
    omitted_lines: Option<usize>,
    tool_summary: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let theme = gutter_ctx.theme;
    let clean_path = path.map(str::trim).filter(|s| !s.is_empty());
    let suppress_path = clean_path.is_some() && clean_path == tool_summary.map(str::trim);

    if let Some(p) = clean_path
        && !suppress_path
    {
        let mut header_spans = vec![Span::styled(p.to_owned(), theme.chrome.muted)];
        if let Some(stats) = (additions.is_some() || deletions.is_some()).then_some(DiffStats {
            additions,
            deletions,
        }) {
            header_spans.push(Span::styled(" ", theme.chrome.muted));
            stats.push_spans(&mut header_spans, theme);
        }
        push_gutter_line(out, Line::from(header_spans), gutter_ctx);
    }

    let hunks = parse_unified_hunks(content);
    if hunks.is_empty() {
        for line in content.lines() {
            let expanded = expand_tabs(line);
            let style = diff_fallback_line_style(&expanded, theme);
            push_gutter_line(
                out,
                Line::from(Span::styled(expanded.into_owned(), style)),
                gutter_ctx,
            );
        }
    } else {
        render_diff_hunks(out, &hunks, lang, gutter_ctx);
    }

    if truncated {
        push_truncated_notice(out, omitted_lines, gutter_ctx);
    }
}

fn render_diff_hunks(
    out: &mut Vec<Line<'static>>,
    hunks: &[DiffHunk<'_>],
    lang: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let theme = gutter_ctx.theme;
    let max_line_no = hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .filter_map(|l| l.old_no.max(l.new_no))
        .max()
        .unwrap_or(1);
    let num_w = digit_width(max_line_no);
    let prefix_w = num_w + 3;
    let fits_line_numbers = gutter_ctx.body_width > prefix_w;
    let clean_lang = lang.map(str::trim).filter(|s| !s.is_empty());

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        if hunk_idx > 0 {
            let sep = if gutter_ctx.ascii { "..." } else { "⋮" };
            let sep_text = if fits_line_numbers && !gutter_ctx.ascii {
                format!("{sep:>num_w$}")
            } else {
                sep.to_owned()
            };
            push_gutter_line(
                out,
                Line::from(Span::styled(sep_text, theme.chrome.muted)),
                gutter_ctx,
            );
        }

        let mut highlighter =
            clean_lang.map_or_else(HighlightState::default, HighlightState::for_lang);

        for diff_line in &hunk.lines {
            let expanded = expand_tabs(diff_line.text);
            let (line_no, sign, gutter_style, code_spans) = match diff_line.kind {
                DiffLineKind::Added => (
                    diff_line.new_no,
                    '+',
                    theme.diff.added.add_modifier(Modifier::DIM),
                    highlight_diff_line(&mut highlighter, &expanded, theme.diff.added, theme),
                ),
                DiffLineKind::Removed => (
                    diff_line.old_no,
                    '-',
                    theme.diff.removed.add_modifier(Modifier::DIM),
                    highlight_diff_line(&mut highlighter, &expanded, theme.diff.removed, theme),
                ),
                DiffLineKind::Context => (
                    diff_line.new_no,
                    ' ',
                    theme.chrome.muted,
                    highlight_context_line(&mut highlighter, &expanded, theme),
                ),
                DiffLineKind::Meta => (
                    None,
                    ' ',
                    theme.chrome.muted,
                    vec![Span::styled(expanded.into_owned(), theme.chrome.muted)],
                ),
            };

            if fits_line_numbers {
                let num_str = line_no.map_or_else(|| " ".repeat(num_w), |n| format!("{n:>num_w$}"));
                let prefix = Span::styled(format!("{num_str} {sign} "), gutter_style);
                let cont = Span::styled(" ".repeat(prefix_w), gutter_style);
                let options = WrapOptions::new(gutter_ctx.width)
                    .initial_indent(vec![gutter_ctx.gutter.clone(), prefix])
                    .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont]);
                out.extend(wrap_owned_line(Line::from(code_spans), &options));
            } else {
                let mut spans = Vec::with_capacity(code_spans.len() + 1);
                spans.push(Span::styled(format!("{sign} "), gutter_style));
                spans.extend(code_spans);
                push_gutter_line(out, Line::from(spans), gutter_ctx);
            }
        }
    }
}

fn highlight_diff_line(
    highlighter: &mut HighlightState,
    text: &str,
    diff_style: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if !highlighter.is_active() {
        return vec![Span::styled(text.to_owned(), diff_style)];
    }
    let mut spans = highlighter.highlight_line(text, theme);
    if let Some(bg) = diff_style.bg {
        for span in &mut spans {
            span.style = span.style.bg(bg);
        }
    } else {
        for span in &mut spans {
            if span.style == theme.markdown.code_block {
                span.style = diff_style;
            }
        }
    }
    spans
}

fn highlight_context_line(
    highlighter: &mut HighlightState,
    text: &str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if !highlighter.is_active() {
        return vec![Span::styled(text.to_owned(), theme.tool.body)];
    }
    highlighter.highlight_line(text, theme)
}

fn diff_fallback_line_style(line: &str, theme: &Theme) -> Style {
    if line.starts_with("@@") {
        theme.markdown.bullet
    } else if line.starts_with("+++") || line.starts_with("---") {
        theme.chrome.muted
    } else if line.starts_with('+') {
        theme.diff.added
    } else if line.starts_with('-') {
        theme.diff.removed
    } else {
        theme.tool.body
    }
}

fn render_markdown_block(
    out: &mut Vec<Line<'static>>,
    title: Option<&str>,
    content: &str,
    truncated: bool,
    omitted_lines: Option<usize>,
    gutter_ctx: &GutterCtx<'_>,
) {
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        push_gutter_line(
            out,
            Line::from(Span::styled(t.to_owned(), gutter_ctx.theme.chrome.muted)),
            gutter_ctx,
        );
    }

    if !content.is_empty() {
        let md_width = u16::try_from(gutter_ctx.body_width).ok().filter(|&w| w > 0);
        let md_opts = MarkdownOptions::new(gutter_ctx.theme)
            .base_style(gutter_ctx.theme.tool.body)
            .width(md_width)
            .ascii(gutter_ctx.ascii);
        let md_lines = render_markdown(content, &md_opts);
        for md_line in md_lines {
            push_gutter_line(out, md_line, gutter_ctx);
        }
    }

    if truncated {
        push_truncated_notice(out, omitted_lines, gutter_ctx);
    }
}

fn render_fields_block(
    out: &mut Vec<Line<'static>>,
    title: Option<&str>,
    fields: &[DisplayField],
    gutter_ctx: &GutterCtx<'_>,
) {
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        push_gutter_line(
            out,
            Line::from(Span::styled(t.to_owned(), gutter_ctx.theme.chrome.muted)),
            gutter_ctx,
        );
    }
    if fields.is_empty() {
        return;
    }

    let max_key_w = fields.iter().map(|f| f.key.width()).max().unwrap_or(0);
    let key_col_w = max_key_w
        .min(MAX_FIELD_KEY_COLS)
        .min(gutter_ctx.body_width.saturating_sub(4).max(1));

    for field in fields {
        let formatted_key = format_aligned_key(&field.key, key_col_w, gutter_ctx.ascii);
        let key_prefix = Span::styled(format!("{formatted_key}: "), gutter_ctx.theme.chrome.muted);
        let prefix_w = key_prefix.width();
        if gutter_ctx.body_width > prefix_w {
            let cont_prefix = Span::styled(" ".repeat(prefix_w), gutter_ctx.theme.chrome.muted);
            let options = WrapOptions::new(gutter_ctx.width)
                .initial_indent(vec![gutter_ctx.gutter.clone(), key_prefix])
                .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont_prefix]);
            out.extend(wrap_line(
                &Line::from(Span::styled(
                    field.value.as_str(),
                    gutter_ctx.theme.tool.body,
                )),
                &options,
            ));
        } else {
            push_gutter_line(
                out,
                Line::from(vec![
                    Span::styled(format!("{}: ", field.key), gutter_ctx.theme.chrome.muted),
                    Span::styled(field.value.clone(), gutter_ctx.theme.tool.body),
                ]),
                gutter_ctx,
            );
        }
    }
}

fn format_aligned_key(key: &str, col_width: usize, ascii: bool) -> String {
    let key_w = key.width();
    match key_w.cmp(&col_width) {
        Ordering::Greater => truncate_to_width(key, col_width, ascii),
        Ordering::Less => format!("{key}{}", " ".repeat(col_width - key_w)),
        Ordering::Equal => key.to_owned(),
    }
}

fn render_text_block(
    out: &mut Vec<Line<'static>>,
    title: Option<&str>,
    content: &str,
    is_error: bool,
    truncated: bool,
    omitted_lines: Option<usize>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let title_style = if is_error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.chrome.muted
    };
    let body_style = if is_error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.tool.body
    };

    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        push_gutter_line(
            out,
            Line::from(Span::styled(t.to_owned(), title_style)),
            gutter_ctx,
        );
    }

    for line in content.lines() {
        let clean = sanitize_body_line(line);
        push_gutter_line(
            out,
            Line::from(Span::styled(clean.into_owned(), body_style)),
            gutter_ctx,
        );
    }

    if truncated {
        push_truncated_notice(out, omitted_lines, gutter_ctx);
    }
}

fn render_metadata_only_fallback(
    out: &mut Vec<Line<'static>>,
    call: ToolCallView<'_>,
    gutter_ctx: &GutterCtx<'_>,
) {
    match call.status {
        ToolCallStatus::Running => {
            _ = render_fallback_args(out, call.arguments, gutter_ctx);
        }
        ToolCallStatus::Ok(output) => {
            if output.is_empty() {
                _ = render_fallback_args(out, call.arguments, gutter_ctx);
            } else {
                render_fallback_output(out, "out", output, gutter_ctx.theme.tool.body, gutter_ctx);
            }
        }
        ToolCallStatus::Error(err) => {
            if err.is_empty() {
                _ = render_fallback_args(out, call.arguments, gutter_ctx);
            } else {
                render_fallback_output(out, "err", err, gutter_ctx.theme.tool.error, gutter_ctx);
            }
        }
    }
}

fn render_structured_fallback(
    out: &mut Vec<Line<'static>>,
    call: ToolCallView<'_>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let emitted_args = render_fallback_args(out, call.arguments, gutter_ctx);
    match call.status {
        ToolCallStatus::Running => {}
        ToolCallStatus::Ok(output) => {
            if emitted_args {
                out.push(Line::from(gutter_ctx.gutter.clone()));
            }
            render_fallback_output(out, "out", output, gutter_ctx.theme.tool.body, gutter_ctx);
        }
        ToolCallStatus::Error(err) => {
            if emitted_args {
                out.push(Line::from(gutter_ctx.gutter.clone()));
            }
            render_fallback_output(out, "err", err, gutter_ctx.theme.tool.error, gutter_ctx);
        }
    }
}

fn render_fallback_args(
    out: &mut Vec<Line<'static>>,
    arguments: &str,
    gutter_ctx: &GutterCtx<'_>,
) -> bool {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return false;
    }

    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
        && !map.is_empty()
    {
        let fields: Vec<DisplayField> = map
            .iter()
            .map(|(k, v)| DisplayField {
                key: k.clone(),
                value: format_field_json_value(v),
            })
            .collect();
        render_fields_block(out, None, &fields, gutter_ctx);
        return true;
    }

    push_labeled_body(out, "args", trimmed, gutter_ctx.theme.tool.body, gutter_ctx);
    true
}

fn render_fallback_output(
    out: &mut Vec<Line<'static>>,
    label: &str,
    text: &str,
    body_style: Style,
    gutter_ctx: &GutterCtx<'_>,
) {
    let trimmed = text.trim();
    if text.len() <= MAX_DISPLAY_BYTES
        && (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Ok(pretty) = serde_json::to_string_pretty(&value)
    {
        let (clamped, truncated, omitted_lines) =
            truncate_display_text(&pretty, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
        render_code_block(
            out,
            Some("json"),
            None,
            None,
            &clamped,
            truncated,
            omitted_lines,
            gutter_ctx,
        );
        return;
    }

    push_labeled_body(out, label, text, body_style, gutter_ctx);
}

fn push_labeled_body(
    out: &mut Vec<Line<'static>>,
    label: &str,
    text: &str,
    body_style: Style,
    gutter_ctx: &GutterCtx<'_>,
) {
    let (clamped, truncated, omitted_lines) =
        truncate_display_text(text, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    let label_style = if body_style == gutter_ctx.theme.tool.error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.chrome.muted
    };
    let label_prefix = Span::styled(format!("{label}: "), label_style);
    let prefix_w = label_prefix.width();
    let cont_prefix = Span::styled(" ".repeat(prefix_w), label_style);
    let fits_prefix = gutter_ctx.body_width > prefix_w;

    let mut raw_lines = clamped.lines();
    let first = sanitize_body_line(raw_lines.next().unwrap_or_default());
    if fits_prefix {
        let options = WrapOptions::new(gutter_ctx.width)
            .initial_indent(vec![gutter_ctx.gutter.clone(), label_prefix])
            .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont_prefix.clone()]);
        out.extend(wrap_owned_line(
            Line::from(Span::styled(first.into_owned(), body_style)),
            &options,
        ));
    } else {
        push_gutter_line(
            out,
            Line::from(vec![
                label_prefix,
                Span::styled(first.into_owned(), body_style),
            ]),
            gutter_ctx,
        );
    }

    for rest in raw_lines {
        let clean = sanitize_body_line(rest);
        if fits_prefix {
            let options = WrapOptions::new(gutter_ctx.width)
                .initial_indent(vec![gutter_ctx.gutter.clone(), cont_prefix.clone()])
                .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont_prefix.clone()]);
            out.extend(wrap_owned_line(
                Line::from(Span::styled(clean.into_owned(), body_style)),
                &options,
            ));
        } else {
            push_gutter_line(
                out,
                Line::from(Span::styled(clean.into_owned(), body_style)),
                gutter_ctx,
            );
        }
    }

    if truncated {
        push_truncated_notice(out, omitted_lines, gutter_ctx);
    }
}

pub(super) fn push_gutter_line(
    out: &mut Vec<Line<'static>>,
    line: Line<'static>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let options = WrapOptions::new(gutter_ctx.width)
        .initial_indent(vec![gutter_ctx.gutter.clone()])
        .subsequent_indent(vec![gutter_ctx.gutter.clone()]);
    out.extend(wrap_owned_line(line, &options));
}

pub(super) fn push_truncated_notice(
    out: &mut Vec<Line<'static>>,
    omitted_lines: Option<usize>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let ellipsis = if gutter_ctx.ascii { "..." } else { "\u{2026}" };
    let text = match omitted_lines {
        Some(1) => format!("{ellipsis} +1 more line"),
        Some(n) if n > 1 => format!("{ellipsis} +{n} more lines"),
        _ => format!("{ellipsis} (truncated)"),
    };
    push_gutter_line(
        out,
        Line::from(Span::styled(text, gutter_ctx.theme.chrome.muted)),
        gutter_ctx,
    );
}

fn digit_width(n: usize) -> usize {
    let mut digits = 1;
    let mut value = n;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

#[cfg(test)]
mod tests;
