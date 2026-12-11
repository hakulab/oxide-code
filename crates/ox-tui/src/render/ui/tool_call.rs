//! Unified semantic renderer for tool call transcript entries.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_SUMMARY_CHARS, ToolDisplay,
    sanitize_single_line, sanitize_single_line_checked, truncate_display_text,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use self::blocks::{is_block_empty, render_display_blocks};
use crate::app::ToolCallStatus;
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_owned_line};
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::{RenderCtx, Theme};

mod blocks;

/// Maximum number of JSON object keys inlined in a header argument summary.
const MAX_INLINE_SUMMARY_KEYS: usize = 3;

/// Minimum display width reserved for a truncated target when sharing space with a badge or
/// duration.
const MIN_TARGET_COLS: usize = 4;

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

fn resolve_badge(call: ToolCallView<'_>, theme: &Theme) -> Option<HeaderBadge<'static>> {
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

fn effective_duration(call: ToolCallView<'_>) -> Option<String> {
    match call.status {
        ToolCallStatus::Running => call
            .started_at
            .and_then(|started| format_duration(started.elapsed())),
        ToolCallStatus::Ok(_) | ToolCallStatus::Error(_) => call.duration.and_then(format_duration),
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
    let min_target_cost = parts
        .target
        .map_or(0, |t| 1 + t.width().min(MIN_TARGET_COLS));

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

/// Splits raw tool arguments into a concise header target and an optional overflow block.
pub(super) fn summarize_args(arguments: &str) -> (Option<String>, Option<DisplayBlock>) {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return (None, None);
    }

    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        let (target, truncated) = sanitize_single_line_checked(trimmed, MAX_SUMMARY_CHARS);
        let multiline = trimmed.contains('\n') || trimmed.contains('\r');
        let overflow = (truncated || multiline)
            .then(|| clamped_text_block(Some("args".to_owned()), trimmed, false));
        return (target, overflow);
    };

    match &value {
        Value::Object(map) if map.is_empty() => (None, None),
        Value::Object(map) if map.len() == 1 => {
            let (k, v) = map.iter().next().expect("single-key map has one entry");
            if let Value::String(s) = v {
                let (sanitized, truncated) = sanitize_single_line_checked(s, MAX_SUMMARY_CHARS);
                let multiline = s.contains('\n') || s.contains('\r');
                let overflow = (truncated || multiline || (!s.is_empty() && sanitized.is_none()))
                    .then(|| clamped_text_block(Some(k.to_owned()), s, false));
                let target = sanitized.or_else(|| sanitize_single_line(&format!("{k}=\"\"")));
                return (target, overflow);
            }
            summarize_object_pairs(map, &value)
        }
        Value::Object(map) => summarize_object_pairs(map, &value),
        _ => {
            let (target, truncated) = sanitize_single_line_checked(trimmed, MAX_SUMMARY_CHARS);
            let overflow =
                truncated.then(|| clamped_json_code_block(Some("args".to_owned()), &value));
            (target, overflow)
        }
    }
}

fn summarize_object_pairs(
    map: &serde_json::Map<String, Value>,
    raw_value: &Value,
) -> (Option<String>, Option<DisplayBlock>) {
    let mut parts = Vec::with_capacity(map.len().min(MAX_INLINE_SUMMARY_KEYS) + 1);
    let mut lossy = map.len() > MAX_INLINE_SUMMARY_KEYS;

    for (k, v) in map.iter().take(MAX_INLINE_SUMMARY_KEYS) {
        let (val, exact) = format_compact_value(v);
        lossy |= !exact;
        parts.push(format!("{k}={val}"));
    }
    if map.len() > MAX_INLINE_SUMMARY_KEYS {
        parts.push(format!("+{}", map.len() - MAX_INLINE_SUMMARY_KEYS));
    }

    let joined = parts.join(" ");
    let (target, truncated) = sanitize_single_line_checked(&joined, MAX_SUMMARY_CHARS);
    let overflow =
        (lossy || truncated).then(|| clamped_json_code_block(Some("args".to_owned()), raw_value));
    (target, overflow)
}

fn format_compact_value(value: &Value) -> (String, bool) {
    match value {
        Value::String(s) => {
            let (clean, truncated) = sanitize_single_line_checked(s, MAX_SUMMARY_CHARS);
            let exact = !truncated && !s.chars().any(char::is_control);
            match clean {
                None => ("\"\"".to_owned(), s.is_empty()),
                Some(text) if text.chars().any(char::is_whitespace) => {
                    (format!("\"{text}\""), exact)
                }
                Some(text) => (text, exact),
            }
        }
        Value::Number(n) => (n.to_string(), true),
        Value::Bool(b) => (b.to_string(), true),
        Value::Null => ("null".to_owned(), true),
        Value::Array(items) if items.is_empty() => ("[]".to_owned(), true),
        Value::Array(items) => (format!("[{}]", items.len()), false),
        Value::Object(map) if map.is_empty() => ("{}".to_owned(), true),
        Value::Object(map) => (format!("{{{}}}", map.len()), false),
    }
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
