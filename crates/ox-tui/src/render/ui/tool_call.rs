//! Unified semantic renderer for tool call transcript entries.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::time::{Duration, Instant};

use ox_core::tools::{
    DisplayBlock, DisplayField, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_SUMMARY_CHARS,
    ToolDisplay, sanitize_single_line, truncate_display_text,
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

/// Maximum number of JSON object keys inlined in a header argument summary.
const MAX_INLINE_SUMMARY_KEYS: usize = 3;

/// Maximum number of scalar items inlined as `[a, b]` or `a, b` in a header argument summary.
const MAX_INLINE_ARRAY_ITEMS: usize = 4;

/// Maximum Unicode scalar count for an inline `[a, b]` array inside a multi-key object summary.
const MAX_INLINE_ARRAY_CHARS: usize = 32;

/// Minimum display width reserved for a truncated target when sharing space with a badge or
/// duration.
const MIN_TARGET_COLS: usize = 4;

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

/// Right-side structural metadata badge in a tool or shell header line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HeaderBadge<'a> {
    Diff(DiffStats),
    Text(Cow<'a, str>, Style),
}

impl HeaderBadge<'_> {
    fn width(&self) -> usize {
        match self {
            Self::Diff(stats) => stats.width(),
            Self::Text(text, _) => text.width(),
        }
    }

    fn push_spans(&self, spans: &mut Vec<Span<'static>>, theme: &Theme) {
        match self {
            Self::Diff(stats) => stats.push_spans(spans, theme),
            Self::Text(text, style) => spans.push(Span::styled(text.clone().into_owned(), *style)),
        }
    }
}

pub(super) struct HeaderParts<'a> {
    pub(super) marker: &'a str,
    pub(super) marker_style: Style,
    pub(super) icon: &'a str,
    pub(super) name: &'a str,
    pub(super) header_style: Style,
    pub(super) target: Option<&'a str>,
    pub(super) target_style: Style,
    pub(super) badge: Option<HeaderBadge<'a>>,
    pub(super) duration: Option<&'a str>,
}

/// Unified normalized representation of a tool call for header, collapsed, and expanded rendering.
struct NormalizedToolCall<'a> {
    target: Option<String>,
    badge: Option<HeaderBadge<'a>>,
    duration: Option<String>,
    collapsed_error: Option<String>,
    blocks: Vec<Cow<'a, DisplayBlock>>,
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

/// Renders a tool call header and, when expanded, its normalized display blocks into `out`.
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

    let normalized = normalize_tool_call(call, theme);
    let width = usize::from(ctx.inner_width);

    out.push(build_header_line(
        HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon,
            name: call.name,
            header_style,
            target: normalized.target.as_deref(),
            target_style: theme.tool.body,
            badge: normalized.badge,
            duration: normalized.duration.as_deref(),
        },
        theme,
        width,
        ctx.ascii,
    ));

    if !ctx.render.expanded {
        if let Some(excerpt) = normalized.collapsed_error.as_deref() {
            render_collapsed_error_line(out, excerpt, marker, width, theme, ctx.ascii);
        }
        return;
    }

    let is_error = matches!(call.status, ToolCallStatus::Error(_));
    let gutter_ctx = GutterCtx::new(theme, marker, is_error, ctx.inner_width, ctx.ascii, None);
    render_display_blocks(
        out,
        &normalized.blocks,
        normalized.target.as_deref(),
        &gutter_ctx,
    );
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

fn normalize_tool_call<'a>(call: ToolCallView<'a>, theme: &Theme) -> NormalizedToolCall<'a> {
    let (target, args_overflow) = resolve_target_and_args(call);

    let explicit_blocks: Vec<Cow<'a, DisplayBlock>> = call
        .display
        .map(|display| {
            display
                .blocks
                .iter()
                .filter(|block| !is_block_empty(block, target.as_deref()))
                .map(Cow::Borrowed)
                .collect()
        })
        .unwrap_or_default();

    let has_args_overflow = args_overflow.is_some();
    let mut blocks =
        Vec::with_capacity(usize::from(has_args_overflow) + explicit_blocks.len().max(1));
    if let Some(overflow) = args_overflow {
        blocks.push(Cow::Owned(overflow));
    }

    if explicit_blocks.is_empty() {
        let synthesized = match call.status {
            ToolCallStatus::Ok(output) if !output.is_empty() => {
                Some(synthesize_output_block(output, false))
            }
            ToolCallStatus::Error(err) if !err.is_empty() => {
                Some(synthesize_output_block(err, true))
            }
            ToolCallStatus::Running | ToolCallStatus::Ok(_) | ToolCallStatus::Error(_) => None,
        };
        if let Some(block) = synthesized
            && !is_block_empty(&block, target.as_deref())
        {
            blocks.push(Cow::Owned(block));
        }
    } else {
        blocks.extend(explicit_blocks);
    }

    let badge = resolve_badge(call, theme);
    let duration = effective_duration(call);
    let output_blocks = &blocks[usize::from(has_args_overflow)..];
    let collapsed_error = extract_collapsed_error(call.status, output_blocks, badge.as_ref());

    NormalizedToolCall {
        target,
        badge,
        duration,
        collapsed_error,
        blocks,
    }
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

fn resolve_target_and_args(call: ToolCallView<'_>) -> (Option<String>, Option<DisplayBlock>) {
    if let Some(explicit) = call
        .display
        .and_then(|d| d.summary.as_deref())
        .and_then(sanitize_single_line)
        .or_else(|| call.summary.and_then(sanitize_single_line))
    {
        return (Some(explicit), None);
    }
    summarize_args(call.arguments)
}

fn resolve_badge<'a>(call: ToolCallView<'a>, theme: &Theme) -> Option<HeaderBadge<'a>> {
    let (is_error, style) = match call.status {
        ToolCallStatus::Running => return None,
        ToolCallStatus::Ok(_) => (false, theme.chrome.muted),
        ToolCallStatus::Error(_) => (true, theme.tool.error),
    };

    let explicit_preview = call
        .display
        .and_then(|d| d.preview.as_deref())
        .and_then(sanitize_single_line)
        .filter(|text| {
            let tautology = if is_error { "error" } else { "ok" };
            !text.eq_ignore_ascii_case(tautology)
        });

    if let Some(stats) = collect_diff_stats(call.display) {
        if is_error
            && let Some(preview) = explicit_preview
            && preview != stats.plain_text()
        {
            return Some(HeaderBadge::Text(Cow::Owned(preview), style));
        }
        return Some(HeaderBadge::Diff(stats));
    }

    if let Some(preview) = explicit_preview {
        return Some(HeaderBadge::Text(Cow::Owned(preview), style));
    }

    match call.status {
        ToolCallStatus::Running | ToolCallStatus::Error(_) => None,
        ToolCallStatus::Ok(output) => match output.lines().count() {
            0 => None,
            1 => Some(HeaderBadge::Text(
                Cow::Borrowed("1 line"),
                theme.chrome.muted,
            )),
            n => Some(HeaderBadge::Text(
                Cow::Owned(format!("{n} lines")),
                theme.chrome.muted,
            )),
        },
    }
}

fn extract_collapsed_error(
    status: &ToolCallStatus,
    blocks: &[Cow<'_, DisplayBlock>],
    badge: Option<&HeaderBadge<'_>>,
) -> Option<String> {
    let ToolCallStatus::Error(err) = status else {
        return None;
    };

    let excerpt = blocks
        .iter()
        .find_map(|block| match block.as_ref() {
            DisplayBlock::Text {
                content,
                is_error: true,
                ..
            } => first_non_empty_sanitized_line(content),
            _ => None,
        })
        .or_else(|| {
            blocks.iter().find_map(|block| match block.as_ref() {
                DisplayBlock::Text { content, .. }
                | DisplayBlock::Code { content, .. }
                | DisplayBlock::Markdown { content, .. } => first_non_empty_sanitized_line(content),
                DisplayBlock::Diff { .. } | DisplayBlock::Fields { .. } => None,
            })
        })
        .or_else(|| first_non_empty_sanitized_line(err))?;

    if let Some(HeaderBadge::Text(label, _)) = badge
        && excerpt.eq_ignore_ascii_case(label)
    {
        return None;
    }

    Some(excerpt)
}

fn render_collapsed_error_line(
    out: &mut Vec<Line<'static>>,
    excerpt: &str,
    marker: &str,
    width: usize,
    theme: &Theme,
    ascii: bool,
) {
    let icon_col = marker.width() + 2;
    let branch = if ascii { "`- " } else { "└ " };
    let prefix_w = icon_col + branch.width();
    if width <= prefix_w {
        return;
    }

    let fitted = truncate_to_width(excerpt, width - prefix_w, ascii);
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
    let badge_w = parts.badge.as_ref().map_or(0, HeaderBadge::width);
    let badge_cost = if badge_w > 0 { 2 + badge_w } else { 0 };
    let min_target_cost = if parts.target.is_some() {
        1 + MIN_TARGET_COLS
    } else {
        0
    };

    let include_badge_intact = badge_cost > 0 && remaining >= badge_cost + min_target_cost;
    if include_badge_intact {
        remaining -= badge_cost;
    }

    let include_duration = dur_cost > 0 && remaining >= dur_cost + min_target_cost;
    if include_duration {
        remaining -= dur_cost;
    }

    if let Some(target) = parts.target {
        if remaining >= 2 {
            let fitted = truncate_to_width(target, remaining - 1, ascii);
            spans.push(Span::styled(format!(" {fitted}"), parts.target_style));
        }
        if include_badge_intact && let Some(badge) = parts.badge {
            spans.push(Span::styled("  ", theme.chrome.muted));
            badge.push_spans(&mut spans, theme);
        }
    } else if let Some(badge) = parts.badge {
        if include_badge_intact {
            spans.push(Span::styled("  ", theme.chrome.muted));
            badge.push_spans(&mut spans, theme);
        } else if remaining >= 3
            && let HeaderBadge::Text(text, style) = badge
        {
            let fitted = truncate_to_width(&text, remaining - 2, ascii);
            spans.push(Span::styled(format!("  {fitted}"), style));
        }
    }

    if include_duration && let Some(duration) = parts.duration {
        spans.push(Span::styled(format!("  {duration}"), theme.chrome.muted));
    }

    Line::from(spans)
}

/// Splits raw tool arguments into a concise header target and an optional overflow block for
/// information that could not be represented losslessly in the header.
pub(super) fn summarize_args(arguments: &str) -> (Option<String>, Option<DisplayBlock>) {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return (None, None);
    }

    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return summarize_raw_text(trimmed);
    };

    match &value {
        Value::Object(map) => match map.len() {
            0 => (None, None),
            1 => {
                let (k, v) = map.iter().next().expect("single-key map has one entry");
                summarize_single_key_object(k, v)
            }
            _ => summarize_multi_key_object(map),
        },
        Value::Array(items) => summarize_array(items, &value),
        Value::String(s) => summarize_raw_text(s),
        Value::Number(_) | Value::Bool(_) | Value::Null => (sanitize_single_line(trimmed), None),
    }
}

fn summarize_raw_text(text: &str) -> (Option<String>, Option<DisplayBlock>) {
    let is_multiline = text.contains(['\n', '\r']);
    let (sanitized, truncated) = sanitize_single_line_checked(text, MAX_SUMMARY_CHARS);
    let overflow = (is_multiline || truncated)
        .then(|| clamped_text_block(Some("args".to_owned()), text, false));
    (sanitized, overflow)
}

fn summarize_string_array(
    items: &[Value],
    overflow_title: &str,
) -> (Option<String>, Option<DisplayBlock>) {
    let mut header_tokens = Vec::with_capacity(items.len());
    let mut raw_tokens = Vec::with_capacity(items.len());
    let mut all_lossless = true;

    for item in items {
        let s = item.as_str().unwrap_or_default();
        if s.is_empty() {
            header_tokens.push("\"\"".to_owned());
            raw_tokens.push("\"\"".to_owned());
            continue;
        }

        if s.chars().any(char::is_whitespace) {
            raw_tokens.push(format!("\"{s}\""));
        } else {
            raw_tokens.push(s.to_owned());
        }

        let has_control = s.chars().any(char::is_control);
        let (sanitized, truncated) = sanitize_single_line_checked(s, MAX_SUMMARY_CHARS);
        match sanitized {
            None => {
                all_lossless = false;
                header_tokens.push("\"\"".to_owned());
            }
            Some(clean) => {
                if has_control || truncated {
                    all_lossless = false;
                }
                if clean.chars().any(char::is_whitespace) {
                    header_tokens.push(format!("\"{clean}\""));
                } else {
                    header_tokens.push(clean);
                }
            }
        }
    }

    let joined_header = header_tokens.join(" ");
    let (final_header, header_truncated) =
        sanitize_single_line_checked(&joined_header, MAX_SUMMARY_CHARS);
    let lossless = all_lossless && !header_truncated;
    let overflow = (!lossless).then(|| {
        clamped_text_block(
            Some(overflow_title.to_owned()),
            &raw_tokens.join(" "),
            false,
        )
    });
    (final_header, overflow)
}

fn summarize_array(items: &[Value], raw_value: &Value) -> (Option<String>, Option<DisplayBlock>) {
    if items.is_empty() {
        return (Some("[]".to_owned()), None);
    }
    if items.iter().all(Value::is_string) {
        return summarize_string_array(items, "args");
    }
    if items.len() <= MAX_INLINE_ARRAY_ITEMS && items.iter().all(is_json_scalar) {
        let mut header_parts = Vec::with_capacity(items.len());
        let mut raw_parts = Vec::with_capacity(items.len());
        let mut all_lossless = true;

        for item in items {
            match item {
                Value::String(s) => {
                    raw_parts.push(s.clone());
                    if s.is_empty() {
                        header_parts.push("\"\"".to_owned());
                    } else {
                        let has_control = s.chars().any(char::is_control);
                        let (sanitized, truncated) =
                            sanitize_single_line_checked(s, MAX_SUMMARY_CHARS);
                        if let Some(clean) = sanitized {
                            if has_control || truncated {
                                all_lossless = false;
                            }
                            header_parts.push(clean);
                        } else {
                            all_lossless = false;
                            header_parts.push("\"\"".to_owned());
                        }
                    }
                }
                Value::Number(n) => {
                    let s = n.to_string();
                    raw_parts.push(s.clone());
                    header_parts.push(s);
                }
                Value::Bool(b) => {
                    let s = b.to_string();
                    raw_parts.push(s.clone());
                    header_parts.push(s);
                }
                Value::Null => {
                    raw_parts.push("null".to_owned());
                    header_parts.push("null".to_owned());
                }
                Value::Array(_) | Value::Object(_) => unreachable!("checked by is_json_scalar"),
            }
        }

        let joined = header_parts.join(", ");
        let (final_header, header_truncated) =
            sanitize_single_line_checked(&joined, MAX_SUMMARY_CHARS);
        let lossless = all_lossless && !header_truncated;
        let overflow = (!lossless)
            .then(|| clamped_text_block(Some("args".to_owned()), &raw_parts.join(", "), false));
        return (final_header, overflow);
    }

    let label = if items.len() == 1 {
        "[1 item]".to_owned()
    } else {
        format!("[{} items]", items.len())
    };
    (
        Some(label),
        Some(clamped_json_code_block(Some("args".to_owned()), raw_value)),
    )
}

fn summarize_single_key_object(k: &str, v: &Value) -> (Option<String>, Option<DisplayBlock>) {
    match v {
        Value::String(s) if !s.is_empty() => {
            let is_multiline = s.contains(['\n', '\r']);
            let (sanitized, truncated) = sanitize_single_line_checked(s, MAX_SUMMARY_CHARS);
            if let Some(clean) = sanitized {
                let overflow = (is_multiline || truncated)
                    .then(|| clamped_text_block(Some(k.to_owned()), s, false));
                (Some(clean), overflow)
            } else {
                (
                    sanitize_single_line(&format!("{k}=\"\"")),
                    Some(clamped_text_block(Some(k.to_owned()), s, false)),
                )
            }
        }
        Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_string) => {
            summarize_string_array(items, k)
        }
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {
            let (inline_val, _) = format_inline_json_value(v);
            let raw = format!("{k}={inline_val}");
            let (header, truncated) = sanitize_single_line_checked(&raw, MAX_SUMMARY_CHARS);
            let overflow = truncated.then(|| DisplayBlock::Fields {
                title: None,
                fields: vec![DisplayField {
                    key: k.to_owned(),
                    value: format_overflow_field_value(v),
                }],
            });
            (header, overflow)
        }
        Value::Array(_) | Value::Object(_) => {
            let (inline_val, lossless) = format_inline_json_value(v);
            let raw = format!("{k}={inline_val}");
            let (header, truncated) = sanitize_single_line_checked(&raw, MAX_SUMMARY_CHARS);
            let overflow =
                (!lossless || truncated).then(|| clamped_json_code_block(Some(k.to_owned()), v));
            (header, overflow)
        }
    }
}

fn summarize_multi_key_object(
    map: &serde_json::Map<String, Value>,
) -> (Option<String>, Option<DisplayBlock>) {
    let total_keys = map.len();
    let mut inline_parts: Vec<String> = Vec::new();
    let mut overflow_fields: Vec<DisplayField> = Vec::new();
    let mut current_chars = 0usize;
    let mut stop_inlining = false;

    for (idx, (k, v)) in map.iter().enumerate() {
        if !stop_inlining && inline_parts.len() < MAX_INLINE_SUMMARY_KEYS {
            let (val_str, mut lossless) = format_inline_json_value(v);
            let entry = format!("{k}={val_str}");
            let entry_chars = entry.chars().count();
            let sep_chars = usize::from(!inline_parts.is_empty());
            let remaining_after = total_keys - (idx + 1);
            let suffix_chars = if remaining_after > 0 {
                2 + digit_width(remaining_after)
            } else {
                0
            };

            if inline_parts.is_empty() && entry_chars + suffix_chars > MAX_SUMMARY_CHARS {
                let budget = MAX_SUMMARY_CHARS.saturating_sub(suffix_chars).max(1);
                let (fitted, _) = sanitize_single_line_checked(&entry, budget);
                if let Some(part) = fitted {
                    current_chars = part.chars().count();
                    inline_parts.push(part);
                }
                lossless = false;
                stop_inlining = true;
            } else if current_chars + sep_chars + entry_chars + suffix_chars <= MAX_SUMMARY_CHARS {
                current_chars += sep_chars + entry_chars;
                inline_parts.push(entry);
            } else {
                stop_inlining = true;
                overflow_fields.push(DisplayField {
                    key: k.clone(),
                    value: format_overflow_field_value(v),
                });
                continue;
            }

            if !lossless {
                overflow_fields.push(DisplayField {
                    key: k.clone(),
                    value: format_overflow_field_value(v),
                });
            }
        } else {
            overflow_fields.push(DisplayField {
                key: k.clone(),
                value: format_overflow_field_value(v),
            });
        }
    }

    let omitted = total_keys.saturating_sub(inline_parts.len());
    if omitted > 0 {
        inline_parts.push(format!("+{omitted}"));
    }

    let target = sanitize_single_line(&inline_parts.join(" "));
    let overflow = (!overflow_fields.is_empty()).then_some(DisplayBlock::Fields {
        title: None,
        fields: overflow_fields,
    });
    (target, overflow)
}

fn format_inline_json_value(value: &Value) -> (String, bool) {
    match value {
        Value::String(s) => {
            if s.is_empty() {
                return ("\"\"".to_owned(), true);
            }
            let is_multiline = s.contains(['\n', '\r']);
            let (sanitized, truncated) = sanitize_single_line_checked(s, MAX_SUMMARY_CHARS);
            match sanitized {
                None => ("\"\"".to_owned(), false),
                Some(clean) => {
                    let lossless = !is_multiline && !truncated;
                    if clean.chars().any(char::is_whitespace) {
                        (format!("\"{clean}\""), lossless)
                    } else {
                        (clean, lossless)
                    }
                }
            }
        }
        Value::Array(items) => format_inline_json_array(items),
        Value::Object(map) => {
            if map.is_empty() {
                ("{}".to_owned(), true)
            } else {
                (format!("{{{}}}", map.len()), false)
            }
        }
        Value::Bool(b) => (b.to_string(), true),
        Value::Number(n) => (n.to_string(), true),
        Value::Null => ("null".to_owned(), true),
    }
}

fn format_inline_json_array(items: &[Value]) -> (String, bool) {
    if items.is_empty() {
        return ("[]".to_owned(), true);
    }
    if items.len() <= MAX_INLINE_ARRAY_ITEMS {
        let mut parts = Vec::with_capacity(items.len());
        let mut all_scalar = true;
        for item in items {
            match item {
                Value::String(s) if !s.is_empty() && !s.contains(['\n', '\r']) => {
                    let (sanitized, truncated) =
                        sanitize_single_line_checked(s, MAX_INLINE_ARRAY_CHARS);
                    if !truncated
                        && let Some(clean) = sanitized
                        && clean == *s
                    {
                        parts.push(clean);
                    } else {
                        all_scalar = false;
                        break;
                    }
                }
                Value::Number(n) => parts.push(n.to_string()),
                Value::Bool(b) => parts.push(b.to_string()),
                Value::Null => parts.push("null".to_owned()),
                _ => {
                    all_scalar = false;
                    break;
                }
            }
        }
        if all_scalar {
            let formatted = format!("[{}]", parts.join(", "));
            if formatted.chars().count() <= MAX_INLINE_ARRAY_CHARS {
                return (formatted, true);
            }
        }
    }
    (format!("[{}]", items.len()), false)
}

fn format_overflow_field_value(value: &Value) -> String {
    let raw = match value {
        Value::String(s) => Cow::Borrowed(s.as_str()),
        Value::Array(items) if items.is_empty() => return "[]".to_owned(),
        Value::Array(items) if items.iter().all(is_json_scalar) => {
            let joined = items
                .iter()
                .map(|item| match item {
                    Value::String(s) => sanitize_single_line(s).unwrap_or_default(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Null => "null".to_owned(),
                    Value::Array(_) | Value::Object(_) => unreachable!("checked by is_json_scalar"),
                })
                .collect::<Vec<_>>()
                .join(", ");
            Cow::Owned(joined)
        }
        Value::Bool(b) => return b.to_string(),
        Value::Number(n) => return n.to_string(),
        Value::Null => return "null".to_owned(),
        Value::Array(_) | Value::Object(_) => Cow::Owned(value.to_string()),
    };
    sanitize_single_line_checked(&raw, MAX_DISPLAY_BYTES)
        .0
        .unwrap_or_default()
}

fn is_json_scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
    )
}

fn synthesize_output_block(text: &str, is_error: bool) -> DisplayBlock {
    if !is_error && text.len() <= MAX_DISPLAY_BYTES {
        let trimmed = text.trim();
        if (trimmed.starts_with('{') || trimmed.starts_with('['))
            && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        {
            return clamped_json_code_block(None, &value);
        }
    }

    clamped_text_block(None, text, is_error)
}

fn clamped_text_block(title: Option<String>, content: &str, is_error: bool) -> DisplayBlock {
    let (clamped, truncated, omitted_lines) =
        truncate_display_text(content, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    DisplayBlock::Text {
        title,
        content: clamped,
        is_error,
        truncated,
        omitted_lines,
    }
}

fn clamped_json_code_block(title: Option<String>, value: &Value) -> DisplayBlock {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    let (clamped, truncated, omitted_lines) =
        truncate_display_text(&pretty, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    DisplayBlock::Code {
        lang: Some("json".to_owned()),
        title,
        start_line: None,
        content: clamped,
        truncated,
        omitted_lines,
    }
}

fn sanitize_single_line_checked(input: &str, max_chars: usize) -> (Option<String>, bool) {
    let mut normalized = String::with_capacity(input.len().min(max_chars + 3));
    let mut char_count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    for ch in input.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if char_count > 0 {
                pending_space = true;
            }
            continue;
        }

        if pending_space {
            if char_count >= max_chars {
                truncated = true;
                break;
            }
            normalized.push(' ');
            char_count += 1;
            pending_space = false;
        }

        if char_count >= max_chars {
            truncated = true;
            break;
        }
        normalized.push(ch);
        char_count += 1;
    }

    if normalized.is_empty() {
        return (None, false);
    }

    if truncated {
        let keep = max_chars.saturating_sub(3);
        if let Some((prefix_end, _)) = normalized.char_indices().nth(keep) {
            normalized.truncate(prefix_end);
        }
        normalized.push_str("...");
    }

    (Some(normalized), truncated)
}

fn render_display_blocks(
    out: &mut Vec<Line<'static>>,
    blocks: &[Cow<'_, DisplayBlock>],
    tool_target: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let mut emitted_any = false;
    for block in blocks {
        if is_block_empty(block.as_ref(), tool_target) {
            continue;
        }
        if emitted_any {
            out.push(Line::from(gutter_ctx.gutter.clone()));
        }
        match block.as_ref() {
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
                tool_target,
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
