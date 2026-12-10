//! Semantic renderer for tool call transcript entries and structured generic fallbacks.

use std::cmp::Ordering;

use ox_core::tools::{DisplayBlock, DisplayField, ToolDisplay, sanitize_single_line};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use crate::app::ToolCallStatus;
use crate::render::highlight::HighlightState;
use crate::render::markdown::render_markdown_with_base_style;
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

#[derive(Clone, Copy)]
struct HeaderParts<'a> {
    marker: &'a str,
    icon: &'a str,
    name: &'a str,
    header_style: Style,
    summary: Option<&'a str>,
    preview: Option<(&'a str, Style)>,
}

struct GutterCtx<'a> {
    theme: &'a Theme,
    gutter: Span<'static>,
    width: usize,
    body_width: usize,
    ascii: bool,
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
    let preview = if ctx.render.expanded {
        None
    } else {
        effective_preview(call, theme)
    };

    out.push(build_header_line(
        HeaderParts {
            marker,
            icon,
            name: call.name,
            header_style,
            summary: summary.as_deref(),
            preview: preview
                .as_ref()
                .map(|(text, style)| (text.as_str(), *style)),
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    if !ctx.render.expanded {
        return;
    }

    let rail = if ctx.ascii { '|' } else { '│' };
    let icon_col = marker.width() + 2;
    let gutter_str = format!("{}{rail} ", " ".repeat(icon_col));
    let gutter_width = gutter_str.width();
    let width = usize::from(ctx.inner_width);
    let gutter_ctx = GutterCtx {
        theme,
        gutter: Span::styled(gutter_str, theme.chrome.muted),
        width,
        body_width: width.saturating_sub(gutter_width),
        ascii: ctx.ascii,
    };

    if let Some(display) = call.display {
        let emitted = render_display_blocks(out, &display.blocks, &gutter_ctx);
        if !emitted {
            render_metadata_only_fallback(out, call, &gutter_ctx);
        }
    } else {
        render_structured_fallback(out, call, &gutter_ctx);
    }
}

fn effective_summary(call: ToolCallView<'_>) -> Option<String> {
    call.display
        .and_then(|d| d.summary.as_deref())
        .and_then(sanitize_single_line)
        .or_else(|| call.summary.and_then(sanitize_single_line))
        .or_else(|| fallback_args_summary(call.arguments))
}

fn effective_preview(call: ToolCallView<'_>, theme: &Theme) -> Option<(String, Style)> {
    let (empty_fallback, style, raw) = match call.status {
        ToolCallStatus::Running => return None,
        ToolCallStatus::Ok(output) => ("ok", theme.chrome.muted, output.as_str()),
        ToolCallStatus::Error(err) => ("error", theme.tool.error, err.as_str()),
    };
    let text = call
        .display
        .and_then(|d| d.preview.as_deref())
        .and_then(sanitize_single_line)
        .unwrap_or_else(|| first_line_preview(raw, empty_fallback));
    Some((text, style))
}

fn first_line_preview(text: &str, empty_fallback: &str) -> String {
    let first = text.lines().next().unwrap_or_default();
    sanitize_single_line(first).unwrap_or_else(|| empty_fallback.to_owned())
}

fn build_header_line(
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
            theme.chrome.muted,
        ));
    }

    let title_str = format!("{} {}", parts.icon, parts.name);
    let title_w = title_str.width();
    let after_marker = width - marker_w;
    if title_w >= after_marker {
        return Line::from(vec![
            Span::styled(marker_str, theme.chrome.muted),
            Span::styled(
                truncate_to_width(&title_str, after_marker, ascii),
                parts.header_style,
            ),
        ]);
    }

    let mut spans = vec![
        Span::styled(marker_str, theme.chrome.muted),
        Span::styled(title_str, parts.header_style),
    ];
    let remaining = after_marker - title_w;

    match (parts.summary, parts.preview) {
        (None, None) => {}
        (Some(summary), None) => {
            if remaining >= 2 {
                let fitted = truncate_to_width(summary, remaining - 1, ascii);
                spans.push(Span::styled(format!(" {fitted}"), theme.tool.body));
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
                spans.push(Span::styled(format!(" {summary}"), theme.tool.body));
                spans.push(Span::styled(format!("  {preview}"), preview_style));
            } else if preview_w <= SHORT_PREVIEW_MAX_COLS
                && 1 + MIN_SUMMARY_COLS + 2 + preview_w <= remaining
            {
                let summary_budget = remaining - 3 - preview_w;
                let fitted_summary = truncate_to_width(summary, summary_budget, ascii);
                spans.push(Span::styled(format!(" {fitted_summary}"), theme.tool.body));
                spans.push(Span::styled(format!("  {preview}"), preview_style));
            } else if remaining >= 1 + MIN_SUMMARY_COLS + 2 + MIN_PREVIEW_COLS {
                let avail = remaining - 3;
                let preview_budget = preview_w
                    .min((avail / 3).max(MIN_PREVIEW_COLS))
                    .min(avail - MIN_SUMMARY_COLS);
                let summary_budget = avail - preview_budget;
                let fitted_summary = truncate_to_width(summary, summary_budget, ascii);
                let fitted_preview = truncate_to_width(preview, preview_budget, ascii);
                spans.push(Span::styled(format!(" {fitted_summary}"), theme.tool.body));
                spans.push(Span::styled(format!("  {fitted_preview}"), preview_style));
            } else if remaining >= 2 {
                let fitted = truncate_to_width(summary, remaining - 1, ascii);
                spans.push(Span::styled(format!(" {fitted}"), theme.tool.body));
            }
        }
    }

    Line::from(spans)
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
    gutter_ctx: &GutterCtx<'_>,
) -> bool {
    let mut emitted_any = false;
    for block in blocks {
        if is_block_empty(block) {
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
                omitted_lines: _,
            } => render_code_block(
                out,
                lang.as_deref(),
                title.as_deref(),
                *start_line,
                content,
                *truncated,
                gutter_ctx,
            ),
            DisplayBlock::Diff {
                path,
                additions,
                deletions,
                content,
                truncated,
                ..
            } => render_diff_block(
                out,
                path.as_deref(),
                *additions,
                *deletions,
                content,
                *truncated,
                gutter_ctx,
            ),
            DisplayBlock::Markdown {
                title,
                content,
                truncated,
                omitted_lines: _,
            } => render_markdown_block(out, title.as_deref(), content, *truncated, gutter_ctx),
            DisplayBlock::Fields { title, fields } => {
                render_fields_block(out, title.as_deref(), fields, gutter_ctx);
            }
            DisplayBlock::Text {
                title,
                content,
                is_error,
                truncated,
                omitted_lines: _,
            } => render_text_block(
                out,
                title.as_deref(),
                content,
                *is_error,
                *truncated,
                gutter_ctx,
            ),
        }
        emitted_any = true;
    }
    emitted_any
}

fn is_block_empty(block: &DisplayBlock) -> bool {
    match block {
        DisplayBlock::Code {
            lang,
            title,
            content,
            truncated,
            ..
        } => {
            !has_non_empty(lang.as_deref())
                && !has_non_empty(title.as_deref())
                && content.is_empty()
                && !truncated
        }
        DisplayBlock::Diff {
            path,
            additions,
            deletions,
            content,
            truncated,
            ..
        } => {
            !has_non_empty(path.as_deref())
                && additions.is_none()
                && deletions.is_none()
                && content.is_empty()
                && !truncated
        }
        DisplayBlock::Markdown {
            title,
            content,
            truncated,
            ..
        } => !has_non_empty(title.as_deref()) && content.trim().is_empty() && !truncated,
        DisplayBlock::Text {
            title,
            content,
            truncated,
            ..
        } => !has_non_empty(title.as_deref()) && content.is_empty() && !truncated,
        DisplayBlock::Fields { title, fields } => {
            !has_non_empty(title.as_deref()) && fields.is_empty()
        }
    }
}

fn has_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|s| !s.trim().is_empty())
}

fn render_code_block(
    out: &mut Vec<Line<'static>>,
    lang: Option<&str>,
    title: Option<&str>,
    start_line: Option<usize>,
    content: &str,
    truncated: bool,
    gutter_ctx: &GutterCtx<'_>,
) {
    let title = title.map(str::trim).filter(|s| !s.is_empty());
    let lang = lang.map(str::trim).filter(|s| !s.is_empty());

    let mut header_spans = Vec::new();
    if let Some(t) = title {
        header_spans.push(Span::styled(t.to_owned(), gutter_ctx.theme.chrome.muted));
    }
    if let Some(l) = lang {
        if !header_spans.is_empty() {
            header_spans.push(Span::styled("  ", gutter_ctx.theme.chrome.muted));
        }
        header_spans.push(Span::styled(
            l.to_owned(),
            gutter_ctx.theme.markdown.code_fence,
        ));
    }
    if !header_spans.is_empty() {
        push_gutter_line(out, Line::from(header_spans), gutter_ctx);
    }

    let mut highlighter = lang.map_or_else(HighlightState::default, HighlightState::for_lang);
    let raw_lines: Vec<&str> = content.lines().collect();

    if let Some(start) = start_line {
        let max_line_no = start.saturating_add(raw_lines.len().saturating_sub(1));
        let num_w = digit_width(max_line_no);
        let cont_prefix = Span::styled(" ".repeat(num_w + 1), gutter_ctx.theme.chrome.muted);
        let fits_gutter_and_num = gutter_ctx.body_width > num_w + 1;

        for (idx, raw_line) in raw_lines.into_iter().enumerate() {
            let line_no = start.saturating_add(idx);
            let num_prefix =
                Span::styled(format!("{line_no:>num_w$} "), gutter_ctx.theme.chrome.muted);
            let code_spans = highlighter.highlight_line(raw_line, gutter_ctx.theme);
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
            let code_spans = highlighter.highlight_line(raw_line, gutter_ctx.theme);
            push_gutter_line(out, Line::from(code_spans), gutter_ctx);
        }
    }

    if truncated {
        push_truncated_notice(out, gutter_ctx);
    }
}

fn render_diff_block(
    out: &mut Vec<Line<'static>>,
    path: Option<&str>,
    additions: Option<usize>,
    deletions: Option<usize>,
    content: &str,
    truncated: bool,
    gutter_ctx: &GutterCtx<'_>,
) {
    let mut header_spans = Vec::new();
    if let Some(p) = path.map(str::trim).filter(|s| !s.is_empty()) {
        header_spans.push(Span::styled(p.to_owned(), gutter_ctx.theme.chrome.muted));
    }
    if let Some(add) = additions {
        if !header_spans.is_empty() {
            header_spans.push(Span::styled(" ", gutter_ctx.theme.chrome.muted));
        }
        header_spans.push(Span::styled(
            format!("+{add}"),
            gutter_ctx.theme.code.string,
        ));
    }
    if let Some(del) = deletions {
        if !header_spans.is_empty() {
            header_spans.push(Span::styled(" ", gutter_ctx.theme.chrome.muted));
        }
        header_spans.push(Span::styled(format!("-{del}"), gutter_ctx.theme.tool.error));
    }
    if !header_spans.is_empty() {
        push_gutter_line(out, Line::from(header_spans), gutter_ctx);
    }

    for line in content.lines() {
        let style = diff_line_style(line, gutter_ctx.theme);
        push_gutter_line(
            out,
            Line::from(Span::styled(line.to_owned(), style)),
            gutter_ctx,
        );
    }

    if truncated {
        push_truncated_notice(out, gutter_ctx);
    }
}

fn diff_line_style(line: &str, theme: &Theme) -> Style {
    if line.starts_with("@@") {
        theme.markdown.bullet
    } else if line.starts_with("+++") || line.starts_with("---") {
        theme.chrome.muted
    } else if line.starts_with('+') {
        theme.code.string
    } else if line.starts_with('-') {
        theme.tool.error
    } else {
        theme.tool.body
    }
}

fn render_markdown_block(
    out: &mut Vec<Line<'static>>,
    title: Option<&str>,
    content: &str,
    truncated: bool,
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
        let md_lines = render_markdown_with_base_style(
            content,
            gutter_ctx.theme.tool.body,
            gutter_ctx.theme,
            md_width,
            gutter_ctx.ascii,
        );
        for md_line in md_lines {
            push_gutter_line(out, md_line, gutter_ctx);
        }
    }

    if truncated {
        push_truncated_notice(out, gutter_ctx);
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
        push_gutter_line(
            out,
            Line::from(Span::styled(line.to_owned(), body_style)),
            gutter_ctx,
        );
    }

    if truncated {
        push_truncated_notice(out, gutter_ctx);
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
                push_labeled_body(out, "out", output, gutter_ctx.theme.tool.body, gutter_ctx);
            }
        }
        ToolCallStatus::Error(err) => {
            if err.is_empty() {
                _ = render_fallback_args(out, call.arguments, gutter_ctx);
            } else {
                push_labeled_body(out, "err", err, gutter_ctx.theme.tool.error, gutter_ctx);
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
            push_labeled_body(out, "out", output, gutter_ctx.theme.tool.body, gutter_ctx);
        }
        ToolCallStatus::Error(err) => {
            if emitted_args {
                out.push(Line::from(gutter_ctx.gutter.clone()));
            }
            push_labeled_body(out, "err", err, gutter_ctx.theme.tool.error, gutter_ctx);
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

fn push_labeled_body(
    out: &mut Vec<Line<'static>>,
    label: &str,
    text: &str,
    body_style: Style,
    gutter_ctx: &GutterCtx<'_>,
) {
    let label_style = if body_style == gutter_ctx.theme.tool.error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.chrome.muted
    };
    let mut raw_lines = text.lines();
    let first = raw_lines.next().unwrap_or_default();
    push_gutter_line(
        out,
        Line::from(vec![
            Span::styled(format!("{label}: "), label_style),
            Span::styled(first.to_owned(), body_style),
        ]),
        gutter_ctx,
    );
    for rest in raw_lines {
        push_gutter_line(
            out,
            Line::from(Span::styled(rest.to_owned(), body_style)),
            gutter_ctx,
        );
    }
}

fn push_gutter_line(out: &mut Vec<Line<'static>>, line: Line<'static>, gutter_ctx: &GutterCtx<'_>) {
    let options = WrapOptions::new(gutter_ctx.width)
        .initial_indent(vec![gutter_ctx.gutter.clone()])
        .subsequent_indent(vec![gutter_ctx.gutter.clone()]);
    out.extend(wrap_owned_line(line, &options));
}

fn push_truncated_notice(out: &mut Vec<Line<'static>>, gutter_ctx: &GutterCtx<'_>) {
    let text = if gutter_ctx.ascii {
        "... (truncated)"
    } else {
        "… (truncated)"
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
