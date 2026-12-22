//! Unified semantic renderer for tool call transcript entries.

mod blocks;

use std::borrow::Cow;
use std::time::{Duration, Instant};

use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, sanitize_single_line,
    truncate_display_text,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use self::blocks::{is_block_empty, render_display_blocks};
use crate::app::ToolCallStatus;
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_owned_line};
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::{RenderCtx, Theme, fg_only};

const FOLD_MARKER_GAP: &str = "  ";
const MIN_TARGET_COLS: usize = 4;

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

#[derive(Clone, Copy)]
pub(super) struct ToolCallCtx<'a> {
    pub(super) render: RenderCtx<'a>,
    pub(super) glyphs: &'a TuiGlyphsConfig,
    pub(super) running_glyph: &'a str,
    pub(super) inner_width: u16,
    pub(super) ascii: bool,
    pub(super) now: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HeaderBadge<'a> {
    Diff(DiffStats),
    Text(Cow<'a, str>, Style),
}

impl HeaderBadge<'_> {
    fn width(&self) -> usize {
        match self {
            Self::Diff(stats) => stats.width(),
            Self::Text(text, _) => crate::sanitize_body_line(text).width(),
        }
    }

    fn push_spans(&self, spans: &mut Vec<Span<'static>>, theme: &Theme) {
        match self {
            Self::Diff(stats) => stats.push_spans(spans, theme),
            Self::Text(text, style) => spans.push(Span::styled(
                crate::sanitize_body_line(text).into_owned(),
                *style,
            )),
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
        let icon_col = marker.width() + FOLD_MARKER_GAP.width();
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

    let width = usize::from(ctx.inner_width);
    let normalized = normalize_tool_call(call, marker, icon, ctx);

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

const fn rail_style(is_error: bool, theme: &Theme) -> Style {
    if is_error {
        theme.tool.error
    } else {
        theme.chrome.border
    }
}

pub(super) use crate::sanitize_body_line;

fn format_duration(duration: Duration) -> Option<String> {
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

fn normalize_tool_call<'a>(
    call: ToolCallView<'a>,
    marker: &str,
    icon: &str,
    ctx: ToolCallCtx<'_>,
) -> NormalizedToolCall<'a> {
    let badge = resolve_badge(call, ctx.render.theme);
    let duration = effective_duration(call, ctx.now);
    let target_budget = compute_target_budget(
        usize::from(ctx.inner_width),
        marker,
        icon,
        call.name,
        badge.as_ref(),
        duration.as_deref(),
    );
    let (target, args_overflow) = resolve_target_and_args(call, target_budget, ctx.ascii);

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

fn resolve_target_and_args(
    call: ToolCallView<'_>,
    max_width: usize,
    ascii: bool,
) -> (Option<String>, Option<DisplayBlock>) {
    if let Some(explicit) = call
        .display
        .and_then(|d| d.summary.as_deref())
        .and_then(sanitize_single_line)
        .or_else(|| call.summary.and_then(sanitize_single_line))
    {
        return (Some(explicit), None);
    }
    summarize_args(call.arguments, max_width, ascii)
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

fn effective_duration(call: ToolCallView<'_>, now: Instant) -> Option<String> {
    match call.status {
        ToolCallStatus::Running => call
            .started_at
            .and_then(|started| format_duration(now.saturating_duration_since(started))),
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
    let icon_col = marker.width() + FOLD_MARKER_GAP.width();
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
    text.lines().find_map(normalize_single_line)
}

fn normalize_single_line(input: &str) -> Option<String> {
    let stripped = crate::strip_ansi_and_controls_multiline(input);
    let mut normalized = String::with_capacity(stripped.len());
    let mut pending_space = false;

    for ch in stripped.chars() {
        if ch.is_whitespace() {
            if !normalized.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            normalized.push(' ');
            pending_space = false;
        }
        normalized.push(ch);
    }

    (!normalized.is_empty()).then_some(normalized)
}

fn reserve_header_extras(
    mut remaining: usize,
    badge: Option<&HeaderBadge<'_>>,
    duration: Option<&str>,
    min_target_cost: usize,
) -> (usize, bool, bool) {
    let dur_cost = duration.map_or(0, |d| 2 + d.width());
    let badge_w = badge.map_or(0, HeaderBadge::width);
    let badge_cost = if badge_w > 0 { 2 + badge_w } else { 0 };

    let include_badge_intact = badge_cost > 0 && remaining >= badge_cost + min_target_cost;
    if include_badge_intact {
        remaining -= badge_cost;
    }

    let include_duration = dur_cost > 0 && remaining >= dur_cost + min_target_cost;
    if include_duration {
        remaining -= dur_cost;
    }

    (remaining, include_badge_intact, include_duration)
}

fn compute_target_budget(
    width: usize,
    marker: &str,
    icon: &str,
    name: &str,
    badge: Option<&HeaderBadge<'_>>,
    duration: Option<&str>,
) -> usize {
    if width == 0 {
        return 0;
    }

    let marker_w = marker.width() + 2;
    if marker_w >= width {
        return 0;
    }

    let after_marker = width - marker_w;
    let title_w = icon.width() + 1 + crate::sanitize_body_line(name).width();
    if title_w >= after_marker {
        return 0;
    }

    let (remaining, _, _) =
        reserve_header_extras(after_marker - title_w, badge, duration, 1 + MIN_TARGET_COLS);
    remaining.saturating_sub(1)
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

    let marker_str = fold_marker_prefix(parts.marker);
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
    let name = crate::sanitize_body_line(parts.name);
    let name_w = name.width();
    let title_w = icon_prefix_w + name_w;
    let name_style = parts.header_style.add_modifier(Modifier::BOLD);

    if title_w >= after_marker {
        if icon_prefix_w < after_marker {
            return Line::from(vec![
                Span::styled(marker_str, parts.marker_style),
                Span::styled(icon_prefix, parts.header_style),
                Span::styled(
                    truncate_to_width(&name, after_marker - icon_prefix_w, ascii),
                    name_style,
                ),
            ]);
        }
        let full_title = format!("{icon_prefix}{name}");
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
        Span::styled(name.into_owned(), name_style),
    ];

    let target = parts.target.map(crate::sanitize_body_line);
    let min_target_cost = target
        .as_deref()
        .map_or(0, |t| 1 + t.width().min(MIN_TARGET_COLS));
    let (remaining, include_badge_intact, include_duration) = reserve_header_extras(
        after_marker - title_w,
        parts.badge.as_ref(),
        parts.duration,
        min_target_cost,
    );

    if let Some(target) = target.as_deref() {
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

pub(super) fn fold_marker_prefix(marker: &str) -> String {
    format!("{marker}{FOLD_MARKER_GAP}")
}

fn summarize_args(
    arguments: &str,
    max_width: usize,
    ascii: bool,
) -> (Option<String>, Option<DisplayBlock>) {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return (None, None);
    }

    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        let normalized = normalize_single_line(trimmed);
        let multiline = trimmed.contains('\n') || trimmed.contains('\r');
        let (target, truncated) = fit_single_line(normalized, max_width, ascii);
        let overflow = (truncated || multiline)
            .then(|| clamped_text_block(Some("args".to_owned()), trimmed, false));
        return (target, overflow);
    };

    match &value {
        Value::Object(map) if map.is_empty() => (None, None),
        Value::Object(map) if map.len() == 1 => {
            let (k, v) = map.iter().next().expect("single-key map has one entry");
            if let Value::String(s) = v {
                let normalized = normalize_single_line(s);
                let multiline = s.contains('\n') || s.contains('\r');
                if let Some(text) = normalized {
                    let (target, truncated) = fit_single_line(Some(text), max_width, ascii);
                    let overflow = (truncated || multiline)
                        .then(|| clamped_text_block(Some(k.to_owned()), s, false));
                    return (target, overflow);
                }
                let fallback = normalize_single_line(&format!("{k}=\"\""));
                let (target, truncated) = fit_single_line(fallback, max_width, ascii);
                let overflow = (truncated || multiline || !s.is_empty())
                    .then(|| clamped_text_block(Some(k.to_owned()), s, false));
                return (target, overflow);
            }
            summarize_object_pairs(map, &value, max_width, ascii)
        }
        Value::Object(map) => summarize_object_pairs(map, &value, max_width, ascii),
        _ => {
            let normalized = normalize_single_line(trimmed);
            let (target, truncated) = fit_single_line(normalized, max_width, ascii);
            let overflow =
                truncated.then(|| clamped_json_code_block(Some("args".to_owned()), &value));
            (target, overflow)
        }
    }
}

fn fit_single_line(text: Option<String>, max_width: usize, ascii: bool) -> (Option<String>, bool) {
    let Some(text) = text else {
        return (None, false);
    };
    if text.width() <= max_width {
        return (Some(text), false);
    }
    if max_width == 0 {
        return (None, true);
    }
    (Some(truncate_to_width(&text, max_width, ascii)), true)
}

fn summarize_object_pairs(
    map: &serde_json::Map<String, Value>,
    raw_value: &Value,
    max_width: usize,
    ascii: bool,
) -> (Option<String>, Option<DisplayBlock>) {
    if max_width == 0 {
        return (
            None,
            Some(clamped_json_code_block(Some("args".to_owned()), raw_value)),
        );
    }

    let mut entries: Vec<(&str, &Value, (u8, usize, &str))> = map
        .iter()
        .map(|(k, v)| (k.as_str(), v, entry_sort_key(k, v)))
        .collect();
    entries.sort_by(|a, b| a.2.cmp(&b.2));

    let total = entries.len();
    let mut parts = Vec::with_capacity(total + 1);
    let mut used_width = 0usize;
    let mut lossy = false;
    let mut shown = 0usize;

    for (idx, (key, value, (tier, _, _))) in entries.into_iter().enumerate() {
        let compact = format_compact_value(value);
        let clean_key = normalize_single_line(key);
        let key_str = clean_key.as_deref().unwrap_or(key);
        let full_pair = format!("{key_str}={}", compact.formatted);
        let pair_w = full_pair.width();
        let sep_w = usize::from(!parts.is_empty());
        let remaining_after = total - (idx + 1);
        let suffix_w = if remaining_after > 0 {
            2 + digit_width(remaining_after)
        } else {
            0
        };

        if used_width + sep_w + pair_w + suffix_w <= max_width {
            parts.push(full_pair);
            used_width += sep_w + pair_w;
            lossy |= !compact.exact;
            shown += 1;
            continue;
        }

        lossy = true;
        let is_first = idx == 0;
        let is_tier0 = tier == 0;
        if is_first || is_tier0 {
            let available = max_width.saturating_sub(used_width + sep_w + suffix_w);
            if let Some(truncated) = truncate_pair(key_str, &compact, available, is_first, ascii) {
                used_width += sep_w + truncated.width();
                parts.push(truncated);
                shown += 1;
            }
        }
        break;
    }

    let omitted = total - shown;
    if omitted > 0 {
        lossy = true;
        let suffix = format!("+{omitted}");
        let sep_w = usize::from(!parts.is_empty());
        if used_width + sep_w + suffix.width() <= max_width {
            parts.push(suffix);
        }
    }

    let target = (!parts.is_empty()).then(|| parts.join(" "));
    let overflow = lossy.then(|| clamped_json_code_block(Some("args".to_owned()), raw_value));
    (target, overflow)
}

fn entry_sort_key<'a>(key: &'a str, value: &Value) -> (u8, usize, &'a str) {
    let is_non_empty_scalar = match value {
        Value::Number(_) => true,
        Value::String(s) => normalize_single_line(s).is_some(),
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => false,
    };
    if is_non_empty_scalar {
        if let Some(rank) = identifier_key_rank(key) {
            return (0, rank, key);
        }
        return (1, usize::MAX, key);
    }
    let tier = match value {
        Value::Array(_) | Value::Object(_) => 3,
        Value::Bool(_) | Value::Null | Value::String(_) | Value::Number(_) => 2,
    };
    (tier, usize::MAX, key)
}

fn identifier_key_rank(key: &str) -> Option<usize> {
    match key.to_ascii_lowercase().as_str() {
        "owner" => Some(0),
        "repo" => Some(1),
        "repository" => Some(2),
        "project" => Some(3),
        "path" => Some(4),
        "file_path" | "filepath" => Some(5),
        "file" => Some(6),
        "url" => Some(7),
        "uri" => Some(8),
        "query" => Some(9),
        "pattern" => Some(10),
        "command" => Some(11),
        "cmd" => Some(12),
        "issue_number" | "issuenumber" => Some(13),
        "pull_number" | "pullnumber" => Some(14),
        "pr_number" => Some(15),
        "id" => Some(16),
        "name" => Some(17),
        "title" => Some(18),
        "target" => Some(19),
        "branch" => Some(20),
        "ref" => Some(21),
        _ => None,
    }
}

struct CompactValue {
    formatted: String,
    quoted: bool,
    exact: bool,
}

fn format_compact_value(value: &Value) -> CompactValue {
    match value {
        Value::String(s) => {
            let clean = normalize_single_line(s);
            let exact = !s.chars().any(char::is_control) && (clean.is_some() || s.is_empty());
            match clean {
                None => CompactValue {
                    formatted: "\"\"".to_owned(),
                    quoted: false,
                    exact: s.is_empty(),
                },
                Some(text) if text.chars().any(char::is_whitespace) => CompactValue {
                    formatted: format!("\"{text}\""),
                    quoted: true,
                    exact,
                },
                Some(text) => CompactValue {
                    formatted: text,
                    quoted: false,
                    exact,
                },
            }
        }
        Value::Number(n) => CompactValue {
            formatted: n.to_string(),
            quoted: false,
            exact: true,
        },
        Value::Bool(b) => CompactValue {
            formatted: b.to_string(),
            quoted: false,
            exact: true,
        },
        Value::Null => CompactValue {
            formatted: "null".to_owned(),
            quoted: false,
            exact: true,
        },
        Value::Array(items) if items.is_empty() => CompactValue {
            formatted: "[]".to_owned(),
            quoted: false,
            exact: true,
        },
        Value::Array(items) => CompactValue {
            formatted: format!("[{}]", items.len()),
            quoted: false,
            exact: false,
        },
        Value::Object(map) if map.is_empty() => CompactValue {
            formatted: "{}".to_owned(),
            quoted: false,
            exact: true,
        },
        Value::Object(map) => CompactValue {
            formatted: format!("{{{}}}", map.len()),
            quoted: false,
            exact: false,
        },
    }
}

fn truncate_pair(
    key: &str,
    val: &CompactValue,
    budget: usize,
    is_first: bool,
    ascii: bool,
) -> Option<String> {
    if budget == 0 {
        return None;
    }

    let prefix = format!("{key}=");
    let prefix_w = prefix.width();
    let min_ellipsis_w = if ascii { 3 } else { 1 };

    if val.quoted {
        let min_inner = if is_first { 1 } else { min_ellipsis_w };
        if budget >= prefix_w + 2 + min_inner {
            let inner = &val.formatted[1..val.formatted.len() - 1];
            let inner_budget = budget - prefix_w - 2;
            let truncated = truncate_to_width(inner, inner_budget, ascii);
            return Some(format!("{prefix}\"{truncated}\""));
        }
        return is_first.then(|| truncate_to_width(key, budget, ascii));
    }

    if val.formatted == "\"\"" {
        return is_first.then(|| truncate_to_width(key, budget, ascii));
    }

    let min_val = if is_first { 1 } else { min_ellipsis_w };
    if budget >= prefix_w + min_val {
        let truncated = truncate_to_width(&val.formatted, budget - prefix_w, ascii);
        return Some(format!("{prefix}{truncated}"));
    }

    is_first.then(|| truncate_to_width(key, budget, ascii))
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
    push_gutter_line_with_indent(out, line, gutter_ctx, false);
}

pub(super) fn push_gutter_markdown_line(
    out: &mut Vec<Line<'static>>,
    line: Line<'static>,
    gutter_ctx: &GutterCtx<'_>,
) {
    push_gutter_line_with_indent(out, line, gutter_ctx, true);
}

fn push_gutter_line_with_indent(
    out: &mut Vec<Line<'static>>,
    line: Line<'static>,
    gutter_ctx: &GutterCtx<'_>,
    hanging_indent: bool,
) {
    let options = WrapOptions::new(gutter_ctx.width)
        .initial_indent(vec![gutter_ctx.gutter.clone()])
        .subsequent_indent(vec![gutter_ctx.gutter.clone()])
        .hanging_indent(hanging_indent);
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
