//! Unified semantic renderer for tool call transcript entries.

mod blocks;

use std::borrow::Cow;
use std::time::{Duration, Instant};

use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, truncate_display_text,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use self::blocks::{
    estimate_display_blocks_lines, is_block_empty, render_args_block, render_display_blocks,
};
use super::disclosure::{
    BoundedBodySpec, INLINE_MAX_BODY_LINES, bound_inline_body_lines, finalize_viewer_cap,
    push_capped_lines, slice_inline_head_tail,
};
use super::primitives::CHROME_LEFT_RAIL;
use crate::app::ToolCallStatus;
use crate::render::transcript_cache::CachedActionHit;
use crate::render::wrapping::{
    WrapOptions, ellipsis_for_width, ellipsis_str, truncate_to_width, wrap_owned_line,
};
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::{RenderCtx, Theme, fg_only};
use crate::{
    has_visible_text, sanitize_body_line, sanitize_single_line_bounded, sanitize_single_line_text,
};

const MIN_TARGET_COLS: usize = 4;
const COMPACT_CONTAINER_MAX_COLS: usize = 80;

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
            Self::Text(text, _) => sanitize_body_line(text).width(),
        }
    }

    fn push_spans(&self, spans: &mut Vec<Span<'static>>, theme: &Theme) {
        match self {
            Self::Diff(stats) => stats.push_spans(spans, theme),
            Self::Text(text, style) => {
                spans.push(Span::styled(sanitize_body_line(text).into_owned(), *style));
            }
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

pub(super) struct RenderedToolCall {
    pub(super) toggleable: bool,
    pub(super) action: Option<CachedActionHit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ArgsBlock {
    Object(Vec<ArgField>),
    Display(DisplayBlock),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ArgField {
    pub(super) key: String,
    pub(super) value: ArgFieldValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ArgFieldValue {
    SingleLine(String),
    Multiline {
        content: String,
        truncated: bool,
        omitted_lines: Option<usize>,
    },
}

#[derive(Clone, Copy)]
enum ArgsBlockMode {
    None,
    Clamped,
    Full,
}

impl ArgsBlockMode {
    fn build(self, trimmed: &str, parsed: Option<&Value>) -> Option<ArgsBlock> {
        match self {
            Self::None => None,
            Self::Clamped => Some(build_args_block(trimmed, parsed, true)),
            Self::Full => Some(build_args_block(trimmed, parsed, false)),
        }
    }
}

struct ResolvedArgs {
    target: Option<String>,
    has_args_block: bool,
    args_block: Option<ArgsBlock>,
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
        let icon_col = fold_marker_icon_col(marker);
        let pad = " ".repeat(icon_col);
        let gutter_str = format!("{pad}{rail} ");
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

    pub(super) fn plain(theme: &'a Theme, inner_width: u16, ascii: bool) -> Self {
        let width = usize::from(inner_width);
        Self {
            theme,
            gutter: Span::raw(""),
            width,
            body_width: width,
            ascii,
        }
    }
}

const fn rail_style(is_error: bool, theme: &Theme) -> Style {
    if is_error {
        theme.tool.error
    } else {
        theme.chrome.border
    }
}

#[cfg(test)]
pub(super) fn render_tool_call(
    out: &mut Vec<Line<'static>>,
    call: ToolCallView<'_>,
    ctx: ToolCallCtx<'_>,
) -> Option<CachedActionHit> {
    render_tool_call_with_action(out, call, ctx, true).action
}

pub(super) fn render_tool_call_with_action(
    out: &mut Vec<Line<'static>>,
    call: ToolCallView<'_>,
    ctx: ToolCallCtx<'_>,
    show_action: bool,
) -> RenderedToolCall {
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        ctx.glyphs.tool_expanded.as_str()
    } else {
        ctx.glyphs.tool_collapsed.as_str()
    };
    let (icon, header_style) = match call.status {
        ToolCallStatus::Running(_) => (ctx.running_glyph, theme.tool.running),
        ToolCallStatus::Ok(_) => (ctx.glyphs.tool_ok.as_str(), theme.tool.ok),
        ToolCallStatus::Error(_) => (ctx.glyphs.tool_error.as_str(), theme.tool.error),
    };

    let width = usize::from(ctx.inner_width);
    let badge = resolve_badge(call, theme, ctx.glyphs);
    let duration = effective_duration(call, ctx.now);
    let block_mode = if ctx.render.expanded {
        ArgsBlockMode::Clamped
    } else {
        ArgsBlockMode::None
    };
    let target_budget = compute_target_budget(
        width,
        marker,
        icon,
        call.name,
        badge.as_ref(),
        duration.as_deref(),
    );
    let resolved = resolve_target_and_args(call, target_budget, ctx.ascii, block_mode);
    let expandable =
        tool_call_is_expandable(call, resolved.target.as_deref(), resolved.has_args_block);

    let expanded_body = if ctx.render.expanded && expandable {
        let is_error = matches!(call.status, ToolCallStatus::Error(_));
        let gutter_ctx = GutterCtx::new(theme, marker, is_error, ctx.inner_width, ctx.ascii, None);
        let (body_lines, pre_omitted) = render_expanded_tool_body(
            call,
            resolved.target.as_deref(),
            resolved.args_block,
            &gutter_ctx,
        );
        (!body_lines.is_empty() || pre_omitted > 0).then_some((gutter_ctx, body_lines, pre_omitted))
    } else {
        None
    };
    let toggleable = if ctx.render.expanded {
        expanded_body.is_some()
    } else {
        expandable
    };
    let empty_marker = (!toggleable).then(|| " ".repeat(marker.width()));
    let header_marker = empty_marker.as_deref().unwrap_or(marker);
    let collapsed_error = (!ctx.render.expanded)
        .then(|| extract_collapsed_error_fast(call, badge.as_ref(), width))
        .flatten();

    out.push(build_header_line(
        HeaderParts {
            marker: header_marker,
            marker_style: theme.chrome.muted,
            icon,
            name: call.name,
            header_style,
            target: resolved.target.as_deref(),
            target_style: theme.tool.body,
            badge,
            duration: duration.as_deref(),
        },
        theme,
        width,
        ctx.ascii,
    ));

    if let Some((gutter_ctx, body_lines, pre_omitted)) = expanded_body {
        let prefix_width = gutter_ctx.gutter.content.width();
        let action = bound_inline_body_lines(
            out,
            body_lines,
            None,
            &BoundedBodySpec {
                prefix: gutter_ctx.gutter,
                prefix_width,
                inner_width: ctx.inner_width,
                pre_omitted,
                theme,
                ascii: ctx.ascii,
                show_action,
            },
        );
        return RenderedToolCall {
            toggleable: true,
            action,
        };
    }

    if let Some(excerpt) = collapsed_error.as_deref() {
        render_collapsed_error_line(out, excerpt, marker, width, theme, ctx.ascii);
    }
    RenderedToolCall {
        toggleable,
        action: None,
    }
}

fn render_expanded_tool_body(
    call: ToolCallView<'_>,
    target: Option<&str>,
    args_overflow: Option<ArgsBlock>,
    gutter_ctx: &GutterCtx<'_>,
) -> (Vec<Line<'static>>, usize) {
    let theme = gutter_ctx.theme;
    let explicit_blocks = collect_explicit_blocks(call.display, target);
    let mut body_lines = Vec::new();
    let mut pre_omitted = 0usize;

    if let Some(overflow) = args_overflow {
        pre_omitted +=
            render_args_block(&mut body_lines, &overflow, target, gutter_ctx, true, None);
    }

    if explicit_blocks.is_empty() {
        let raw_output = match call.status {
            ToolCallStatus::Ok(output) if !output.is_empty() => Some((output.as_str(), false)),
            ToolCallStatus::Error(err) if !err.is_empty() => Some((err.as_str(), true)),
            ToolCallStatus::Running(_) | ToolCallStatus::Ok(_) | ToolCallStatus::Error(_) => None,
        };
        if let Some((text, output_is_error)) = raw_output {
            if !body_lines.is_empty() {
                body_lines.push(Line::from(gutter_ctx.gutter.clone()));
            }
            if let Some(json_value) = parse_inline_json_output(text, output_is_error) {
                let block = build_json_code_block(None, &json_value, false);
                pre_omitted += render_display_blocks(
                    &mut body_lines,
                    &[Cow::Owned(block)],
                    target,
                    gutter_ctx,
                    true,
                    None,
                );
            } else if !output_is_error && call.name == ox_core::subagent::INVOKE_SUBAGENT_TOOL_NAME
            {
                let block = clamped_markdown_block(text);
                pre_omitted += render_display_blocks(
                    &mut body_lines,
                    &[Cow::Owned(block)],
                    target,
                    gutter_ctx,
                    true,
                    None,
                );
            } else {
                let total_raw = text.lines().count();
                let body_style = if output_is_error {
                    theme.tool.error
                } else {
                    theme.tool.body
                };
                if total_raw > INLINE_MAX_BODY_LINES {
                    let (selected, skipped) = slice_inline_head_tail(text.lines(), true);
                    for (_, line) in selected {
                        let clean = sanitize_body_line(line);
                        push_gutter_line(
                            &mut body_lines,
                            Line::from(Span::styled(clean.into_owned(), body_style)),
                            gutter_ctx,
                        );
                    }
                    pre_omitted += skipped;
                } else {
                    let block = build_text_block(None, text, output_is_error, true);
                    pre_omitted += render_display_blocks(
                        &mut body_lines,
                        &[Cow::Owned(block)],
                        target,
                        gutter_ctx,
                        true,
                        None,
                    );
                }
            }
        }
    } else {
        if !body_lines.is_empty() {
            body_lines.push(Line::from(gutter_ctx.gutter.clone()));
        }
        pre_omitted += render_display_blocks(
            &mut body_lines,
            &explicit_blocks,
            target,
            gutter_ctx,
            true,
            None,
        );
    }

    (body_lines, pre_omitted)
}

pub(super) fn render_tool_call_full(
    out: &mut Vec<Line<'static>>,
    call: ToolCallView<'_>,
    theme: &Theme,
    width: u16,
    ascii: bool,
    max_lines: usize,
) {
    let gutter_ctx = GutterCtx::plain(theme, width, ascii);
    let resolved = resolve_target_and_args(call, usize::from(width), ascii, ArgsBlockMode::Full);
    let target = resolved.target;
    let args_overflow = resolved.args_block;
    let explicit_blocks = viewer_blocks(call, target.as_deref());

    let mut omitted = 0usize;
    if let Some(overflow) = args_overflow {
        omitted += render_args_block(
            out,
            &overflow,
            target.as_deref(),
            &gutter_ctx,
            false,
            Some(max_lines),
        );
    }

    if !explicit_blocks.is_empty() {
        if out.len() >= max_lines {
            omitted = omitted.saturating_add(estimate_display_blocks_lines(&explicit_blocks));
        } else {
            if !out.is_empty() {
                out.push(Line::default());
            }
            omitted += render_display_blocks(
                out,
                &explicit_blocks,
                target.as_deref(),
                &gutter_ctx,
                false,
                Some(max_lines),
            );
        }
        finalize_viewer_cap(out, max_lines, omitted, theme, width, ascii);
        return;
    }

    let raw_output = match call.status {
        ToolCallStatus::Running(_) => {
            if out.is_empty() {
                out.push(Line::from(Span::styled("Running...", theme.tool.running)));
            }
            finalize_viewer_cap(out, max_lines, omitted, theme, width, ascii);
            return;
        }
        ToolCallStatus::Ok(output) if !output.is_empty() => Some((output.as_str(), false)),
        ToolCallStatus::Error(err) if !err.is_empty() => Some((err.as_str(), true)),
        ToolCallStatus::Ok(_) | ToolCallStatus::Error(_) => None,
    };

    let Some((text, is_error)) = raw_output else {
        if out.is_empty() {
            out.push(Line::from(Span::styled("(no output)", theme.chrome.muted)));
        }
        finalize_viewer_cap(out, max_lines, omitted, theme, width, ascii);
        return;
    };

    if out.len() >= max_lines {
        let remaining = omitted.saturating_add(text.lines().count());
        finalize_viewer_cap(out, max_lines, remaining, theme, width, ascii);
        return;
    }

    if !out.is_empty() {
        out.push(Line::default());
    }

    if let Some(json_value) = parse_inline_json_output(text, is_error) {
        let block = build_json_code_block(None, &json_value, false);
        omitted += render_display_blocks(
            out,
            &[Cow::Owned(block)],
            target.as_deref(),
            &gutter_ctx,
            false,
            Some(max_lines),
        );
        finalize_viewer_cap(out, max_lines, omitted, theme, width, ascii);
        return;
    }

    let body_style = if is_error {
        theme.tool.error
    } else {
        theme.tool.body
    };
    push_capped_lines(
        out,
        text.lines(),
        max_lines,
        theme,
        width,
        ascii,
        |dst, raw_line| {
            let clean = sanitize_body_line(raw_line);
            push_gutter_line(
                dst,
                Line::from(Span::styled(clean.into_owned(), body_style)),
                &gutter_ctx,
            );
        },
    );
}

fn viewer_blocks<'a>(call: ToolCallView<'a>, target: Option<&str>) -> Vec<Cow<'a, DisplayBlock>> {
    let blocks = collect_explicit_blocks(call.display, target);
    let ToolCallStatus::Ok(text) = call.status else {
        return blocks;
    };
    if text.trim().is_empty() {
        return blocks;
    }
    match blocks.as_slice() {
        [block] => {
            let DisplayBlock::Markdown {
                title,
                content,
                truncated: true,
                omitted_lines,
            } = block.as_ref()
            else {
                return blocks;
            };
            // Hooks can append model-only context. Wire clamping may strip a final blank line.
            let (preview, _, omitted) =
                truncate_display_text(text, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
            if omitted != *omitted_lines || preview.trim_end() != content.trim_end() {
                return blocks;
            }
            vec![Cow::Owned(DisplayBlock::Markdown {
                title: title.clone(),
                content: text.clone(),
                truncated: false,
                omitted_lines: None,
            })]
        }
        [] if call.name == ox_core::subagent::INVOKE_SUBAGENT_TOOL_NAME
            && parse_inline_json_output(text, false).is_none() =>
        {
            vec![Cow::Owned(DisplayBlock::Markdown {
                title: None,
                content: text.clone(),
                truncated: false,
                omitted_lines: None,
            })]
        }
        _ => blocks,
    }
}

pub(super) fn tool_call_title_target(call: ToolCallView<'_>) -> Option<String> {
    if let Some(explicit) = explicit_summary(call) {
        return Some(explicit);
    }
    summarize_args_with_options(call.arguments, 80, false, ArgsBlockMode::None, false).target
}

fn tool_call_is_expandable(
    call: ToolCallView<'_>,
    target: Option<&str>,
    has_args_block: bool,
) -> bool {
    if has_args_block || has_explicit_blocks(call.display, target) {
        return true;
    }
    match call.status {
        ToolCallStatus::Running(_) => false,
        ToolCallStatus::Ok(output) => {
            if call.name == ox_core::subagent::INVOKE_SUBAGENT_TOOL_NAME
                && parse_inline_json_output(output, false).is_none()
            {
                !output.trim().is_empty()
            } else {
                !output.is_empty()
            }
        }
        ToolCallStatus::Error(err) => !err.is_empty(),
    }
}

fn has_explicit_blocks(display: Option<&ToolDisplay>, target: Option<&str>) -> bool {
    display.is_some_and(|display| {
        display
            .blocks
            .iter()
            .any(|block| !is_block_empty(block, target))
    })
}

fn build_args_block(trimmed: &str, parsed: Option<&Value>, clamp: bool) -> ArgsBlock {
    let Some(value) = parsed else {
        return ArgsBlock::Display(build_text_block(None, trimmed, false, clamp));
    };
    if let Value::Object(map) = value {
        return ArgsBlock::Object(build_object_arg_fields(map, clamp));
    }
    ArgsBlock::Display(build_json_code_block(None, value, clamp))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ArgTier {
    Identifier(usize),
    SingleLine,
    Multiline,
}

fn build_object_arg_fields(map: &serde_json::Map<String, Value>, clamp: bool) -> Vec<ArgField> {
    let mut entries: Vec<((ArgTier, &str), ArgFieldValue)> = map
        .iter()
        .map(|(k, v)| {
            let (tier, value) = classify_arg_entry(k, v, clamp);
            ((tier, k.as_str()), value)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    entries
        .into_iter()
        .map(|((_, key), value)| ArgField {
            key: sanitize_single_line_text(key).unwrap_or_default(),
            value,
        })
        .collect()
}

fn classify_arg_entry(key: &str, value: &Value, clamp: bool) -> (ArgTier, ArgFieldValue) {
    match value {
        Value::String(s) if s.contains('\n') || s.contains('\r') => {
            let normalized: Cow<'_, str> = if s.contains('\r') {
                Cow::Owned(s.replace("\r\n", "\n").replace('\r', "\n"))
            } else {
                Cow::Borrowed(s)
            };
            let (content, truncated, omitted_lines) = if clamp {
                truncate_display_text(&normalized, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES)
            } else {
                (normalized.into_owned(), false, None)
            };
            (
                ArgTier::Multiline,
                ArgFieldValue::Multiline {
                    content,
                    truncated,
                    omitted_lines,
                },
            )
        }
        Value::String(s) => {
            let tier = if has_visible_text(s) {
                identifier_key_rank(key).map_or(ArgTier::SingleLine, ArgTier::Identifier)
            } else {
                ArgTier::SingleLine
            };
            let clamped: Cow<'_, str> = if clamp && s.len() > MAX_DISPLAY_BYTES {
                Cow::Owned(truncate_display_text(s, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES).0)
            } else {
                Cow::Borrowed(s)
            };
            (
                tier,
                ArgFieldValue::SingleLine(sanitize_body_line(&clamped).into_owned()),
            )
        }
        Value::Number(n) => {
            let tier = identifier_key_rank(key).map_or(ArgTier::SingleLine, ArgTier::Identifier);
            (tier, ArgFieldValue::SingleLine(n.to_string()))
        }
        Value::Bool(b) => (
            ArgTier::SingleLine,
            ArgFieldValue::SingleLine(b.to_string()),
        ),
        Value::Null => (
            ArgTier::SingleLine,
            ArgFieldValue::SingleLine("null".to_owned()),
        ),
        Value::Array(_) | Value::Object(_) => {
            if let Some(compact) = compact_single_line_container(value) {
                (
                    ArgTier::SingleLine,
                    ArgFieldValue::SingleLine(sanitize_body_line(&compact).into_owned()),
                )
            } else {
                let pretty =
                    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
                let (content, truncated, omitted_lines) = if clamp {
                    truncate_display_text(&pretty, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES)
                } else {
                    (pretty, false, None)
                };
                (
                    ArgTier::Multiline,
                    ArgFieldValue::Multiline {
                        content,
                        truncated,
                        omitted_lines,
                    },
                )
            }
        }
    }
}

fn compact_single_line_container(value: &Value) -> Option<String> {
    let is_flat_scalar = |v: &Value| match v {
        Value::String(s) => !s.contains('\n') && !s.contains('\r'),
        Value::Number(_) | Value::Bool(_) | Value::Null => true,
        Value::Array(_) | Value::Object(_) => false,
    };
    let flat = match value {
        Value::Array(items) => items.iter().all(is_flat_scalar),
        Value::Object(map) => map.values().all(is_flat_scalar),
        _ => false,
    };
    if !flat {
        return None;
    }
    let compact = serde_json::to_string(value).ok()?;
    (compact.width() <= COMPACT_CONTAINER_MAX_COLS).then_some(compact)
}

fn parse_expandable_arguments(arguments: &str) -> Option<(&str, Option<Value>)> {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return None;
    }
    let parsed = (trimmed.len() <= MAX_DISPLAY_BYTES)
        .then(|| serde_json::from_str::<Value>(trimmed).ok())
        .flatten();
    if matches!(&parsed, Some(Value::Object(map)) if map.is_empty()) {
        return None;
    }
    Some((trimmed, parsed))
}

fn collect_explicit_blocks<'a>(
    display: Option<&'a ToolDisplay>,
    target: Option<&str>,
) -> Vec<Cow<'a, DisplayBlock>> {
    display
        .map(|display| {
            display
                .blocks
                .iter()
                .filter(|block| !is_block_empty(block, target))
                .map(Cow::Borrowed)
                .collect()
        })
        .unwrap_or_default()
}

fn explicit_summary(call: ToolCallView<'_>) -> Option<String> {
    call.display
        .and_then(|d| d.summary.as_deref())
        .and_then(sanitize_single_line_text)
        .or_else(|| call.summary.and_then(sanitize_single_line_text))
}

fn parse_inline_json_output(text: &str, is_error: bool) -> Option<Value> {
    if is_error || text.len() > MAX_DISPLAY_BYTES {
        return None;
    }
    let trimmed = text.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    serde_json::from_str::<Value>(trimmed).ok()
}

fn resolve_badge(
    call: ToolCallView<'_>,
    theme: &Theme,
    glyphs: &TuiGlyphsConfig,
) -> Option<HeaderBadge<'static>> {
    let (is_error, style) = match call.status {
        ToolCallStatus::Running(live_progress) => {
            let detail = sanitize_single_line_text(live_progress.as_deref()?)?;
            let label = detail.replace(" · ", &glyphs.status_separator);
            return Some(HeaderBadge::Text(Cow::Owned(label), theme.tool.running));
        }
        ToolCallStatus::Ok(_) => (false, theme.chrome.muted),
        ToolCallStatus::Error(_) => (true, theme.tool.error),
    };

    let explicit_preview = call
        .display
        .and_then(|d| d.preview.as_deref())
        .and_then(sanitize_single_line_text)
        .filter(|text| {
            let tautology = if is_error { "error" } else { "ok" };
            !text.eq_ignore_ascii_case(tautology)
        })
        .map(|text| text.replace(" · ", &glyphs.status_separator));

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
        ToolCallStatus::Running(_) | ToolCallStatus::Error(_) => None,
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
        ToolCallStatus::Running(_) => call
            .started_at
            .and_then(|started| format_duration(now.saturating_duration_since(started))),
        ToolCallStatus::Ok(_) | ToolCallStatus::Error(_) => call.duration.and_then(format_duration),
    }
}

pub(crate) fn format_duration(duration: Duration) -> Option<String> {
    let secs = duration.as_secs();
    if secs < 1 {
        return None;
    }
    if secs < 60 {
        let tenths = duration.subsec_millis() / 100;
        return Some(format!("{secs}.{tenths}s"));
    }
    Some(crate::app::format_elapsed_compact(duration))
}

fn resolve_target_and_args(
    call: ToolCallView<'_>,
    target_budget: usize,
    ascii: bool,
    block_mode: ArgsBlockMode,
) -> ResolvedArgs {
    let always_include_args = matches!(call.status, ToolCallStatus::Running(_));
    if let Some(explicit) = explicit_summary(call) {
        let (has_args_block, args_block) = if always_include_args
            && let Some((trimmed, parsed)) = parse_expandable_arguments(call.arguments)
        {
            (true, block_mode.build(trimmed, parsed.as_ref()))
        } else {
            (false, None)
        };
        return ResolvedArgs {
            target: Some(explicit),
            has_args_block,
            args_block,
        };
    }

    summarize_args_with_options(
        call.arguments,
        target_budget,
        ascii,
        block_mode,
        always_include_args,
    )
}

fn compute_target_budget(
    width: usize,
    marker: &str,
    icon: &str,
    name: &str,
    badge: Option<&HeaderBadge<'_>>,
    duration: Option<&str>,
) -> usize {
    let clean_name = sanitize_body_line(name);
    let prefix_w = header_prefix_width(marker, icon, &clean_name);
    if prefix_w >= width {
        return 0;
    }

    let (remaining, _, _) =
        reserve_header_extras(width - prefix_w, badge, duration, 1 + MIN_TARGET_COLS);
    remaining.saturating_sub(1)
}

#[cfg(test)]
fn summarize_args(
    arguments: &str,
    max_width: usize,
    ascii: bool,
) -> (Option<String>, Option<ArgsBlock>) {
    let resolved =
        summarize_args_with_options(arguments, max_width, ascii, ArgsBlockMode::Clamped, false);
    (resolved.target, resolved.args_block)
}

fn summarize_args_with_options(
    arguments: &str,
    max_width: usize,
    ascii: bool,
    block_mode: ArgsBlockMode,
    always_include_args: bool,
) -> ResolvedArgs {
    let Some((trimmed, parsed)) = parse_expandable_arguments(arguments) else {
        return ResolvedArgs {
            target: None,
            has_args_block: false,
            args_block: None,
        };
    };

    let (target, has_overflow) = match &parsed {
        None => {
            let (target, truncated) = fit_single_line(
                sanitize_single_line_bounded(trimmed, max_width),
                max_width,
                ascii,
            );
            (
                target,
                truncated || trimmed.contains('\n') || trimmed.contains('\r'),
            )
        }
        Some(Value::Object(map)) if map.len() == 1 => {
            let (k, v) = map.iter().next().expect("single-key map has one entry");
            if let Value::String(s) = v {
                if let Some(bounded) = sanitize_single_line_bounded(s, max_width) {
                    let (target, truncated) = fit_single_line(Some(bounded), max_width, ascii);
                    (target, truncated || s.contains('\n') || s.contains('\r'))
                } else {
                    let (key_str, key_lossy) = sanitize_arg_key(k, max_width);
                    let full = format_pair(&key_str, "", true);
                    let (target, truncated) = if full.width() <= max_width {
                        (Some(full), false)
                    } else {
                        let fallback = (max_width > 0 && !key_str.is_empty())
                            .then(|| truncate_to_width(&key_str, max_width, ascii));
                        (fallback, true)
                    };
                    (target, truncated || key_lossy || !s.is_empty())
                }
            } else {
                summarize_object_pairs(map, max_width, ascii)
            }
        }
        Some(Value::Object(map)) => summarize_object_pairs(map, max_width, ascii),
        Some(_) => fit_single_line(
            sanitize_single_line_bounded(trimmed, max_width),
            max_width,
            ascii,
        ),
    };

    let has_args_block = always_include_args || has_overflow;
    let args_block = if has_args_block {
        block_mode.build(trimmed, parsed.as_ref())
    } else {
        None
    };
    ResolvedArgs {
        target,
        has_args_block,
        args_block,
    }
}

fn fit_single_line(
    bounded: Option<(String, bool)>,
    max_width: usize,
    ascii: bool,
) -> (Option<String>, bool) {
    let Some((text, exceeded)) = bounded else {
        return (None, false);
    };
    if max_width == 0 {
        return (None, true);
    }
    if !exceeded && text.width() <= max_width {
        return (Some(text), false);
    }
    (Some(truncate_to_width(&text, max_width, ascii)), true)
}

fn sanitize_arg_key(key: &str, max_width: usize) -> (String, bool) {
    match sanitize_single_line_bounded(key, max_width) {
        Some((clean, exceeded)) => {
            let lossy = exceeded || clean != key;
            (clean, lossy)
        }
        None => (String::new(), !key.is_empty()),
    }
}

fn summarize_object_pairs(
    map: &serde_json::Map<String, Value>,
    max_width: usize,
    ascii: bool,
) -> (Option<String>, bool) {
    if max_width == 0 {
        return (None, true);
    }

    let mut entries: Vec<(&str, &Value, (EntryTier, &str))> = map
        .iter()
        .map(|(k, v)| (k.as_str(), v, entry_sort_key(k, v)))
        .collect();
    entries.sort_by(|a, b| a.2.cmp(&b.2));

    let total = entries.len();
    let mut parts = Vec::with_capacity(total + 1);
    let mut used_width = 0usize;
    let mut lossy = false;

    for (idx, (key, value, (tier, _))) in entries.into_iter().enumerate() {
        let compact = format_compact_value(value, max_width);
        let (key_str, key_lossy) = sanitize_arg_key(key, max_width);
        let full_pair = format_pair(&key_str, &compact.text, compact.quoted);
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
            lossy |= key_lossy || !compact.exact;
            continue;
        }

        lossy = true;
        let is_first = idx == 0;
        let is_identifier = matches!(tier, EntryTier::Identifier(_));
        if is_first || is_identifier {
            let available = max_width.saturating_sub(used_width + sep_w + suffix_w);
            if let Some(truncated) = truncate_pair(&key_str, &compact, available, is_first, ascii) {
                used_width += sep_w + truncated.width();
                parts.push(truncated);
            }
        }
        break;
    }

    let omitted = total - parts.len();
    if omitted > 0 {
        lossy = true;
        let suffix = format!("+{omitted}");
        let sep_w = usize::from(!parts.is_empty());
        if used_width + sep_w + suffix.width() <= max_width {
            parts.push(suffix);
        }
    }

    let target = (!parts.is_empty()).then(|| parts.join(" "));
    (target, lossy)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EntryTier {
    Identifier(usize),
    Scalar,
    LowSignal,
    Container,
}

fn entry_sort_key<'a>(key: &'a str, value: &Value) -> (EntryTier, &'a str) {
    let tier = match value {
        Value::Number(_) => {
            identifier_key_rank(key).map_or(EntryTier::Scalar, EntryTier::Identifier)
        }
        Value::String(s) if has_visible_text(s) => {
            identifier_key_rank(key).map_or(EntryTier::Scalar, EntryTier::Identifier)
        }
        Value::Bool(_) | Value::Null | Value::String(_) => EntryTier::LowSignal,
        Value::Array(_) | Value::Object(_) => EntryTier::Container,
    };
    (tier, key)
}

const IDENTIFIER_KEYS: &[&[&str]] = &[
    &["owner"],
    &["repo"],
    &["repository"],
    &["project"],
    &["path"],
    &["file_path", "filePath"],
    &["file"],
    &["url"],
    &["uri"],
    &["query"],
    &["pattern"],
    &["command"],
    &["cmd"],
    &["issue_number", "issueNumber"],
    &["pull_number", "pullNumber"],
    &["pr_number", "prNumber"],
    &["id"],
    &["name"],
    &["title"],
    &["target"],
    &["branch"],
    &["ref"],
];

fn identifier_key_rank(key: &str) -> Option<usize> {
    IDENTIFIER_KEYS
        .iter()
        .position(|aliases| aliases.iter().any(|alias| key.eq_ignore_ascii_case(alias)))
}

struct CompactValue {
    text: String,
    quoted: bool,
    exact: bool,
}

fn format_compact_value(value: &Value, max_width: usize) -> CompactValue {
    match value {
        Value::String(s) => match sanitize_single_line_bounded(s, max_width) {
            None => CompactValue {
                text: String::new(),
                quoted: true,
                exact: s.is_empty(),
            },
            Some((text, exceeded)) => {
                let quoted = text.chars().any(char::is_whitespace);
                let exact = !exceeded && text == *s;
                CompactValue {
                    text,
                    quoted,
                    exact,
                }
            }
        },
        Value::Number(n) => CompactValue {
            text: n.to_string(),
            quoted: false,
            exact: true,
        },
        Value::Bool(b) => CompactValue {
            text: b.to_string(),
            quoted: false,
            exact: true,
        },
        Value::Null => CompactValue {
            text: "null".to_owned(),
            quoted: false,
            exact: true,
        },
        Value::Array(items) if items.is_empty() => CompactValue {
            text: "[]".to_owned(),
            quoted: false,
            exact: true,
        },
        Value::Array(items) => {
            let len = items.len();
            CompactValue {
                text: format!("[{len}]"),
                quoted: false,
                exact: false,
            }
        }
        Value::Object(map) if map.is_empty() => CompactValue {
            text: "{}".to_owned(),
            quoted: false,
            exact: true,
        },
        Value::Object(map) => {
            let len = map.len();
            CompactValue {
                text: format!("{{{len}}}"),
                quoted: false,
                exact: false,
            }
        }
    }
}

fn format_pair(key: &str, value: &str, quoted: bool) -> String {
    if quoted {
        format!(r#"{key}="{value}""#)
    } else {
        format!("{key}={value}")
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

    let fallback = || (is_first && !key.is_empty()).then(|| truncate_to_width(key, budget, ascii));
    if val.text.is_empty() {
        return fallback();
    }

    let prefix_w = key.width() + 1;
    let quote_w = if val.quoted { 2 } else { 0 };
    let min_ellipsis_w = ellipsis_for_width(usize::MAX, ascii).width();
    let min_val_w = if is_first { 1 } else { min_ellipsis_w + 1 };
    let overhead = prefix_w + quote_w;

    if budget >= overhead + min_val_w {
        let val_budget = budget - overhead;
        let truncated = truncate_to_width(&val.text, val_budget, ascii);
        if is_first || truncated != ellipsis_for_width(val_budget, ascii) {
            return Some(format_pair(key, &truncated, val.quoted));
        }
    }

    fallback()
}

fn build_text_block(
    title: Option<String>,
    content: &str,
    is_error: bool,
    clamp: bool,
) -> DisplayBlock {
    let (content, truncated, omitted_lines) = if clamp {
        truncate_display_text(content, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES)
    } else {
        (content.to_owned(), false, None)
    };
    DisplayBlock::Text {
        title,
        content,
        is_error,
        truncated,
        omitted_lines,
    }
}

fn build_json_code_block(title: Option<String>, value: &Value, clamp: bool) -> DisplayBlock {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    let (content, truncated, omitted_lines) = if clamp {
        truncate_display_text(&pretty, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES)
    } else {
        (pretty, false, None)
    };
    DisplayBlock::Code {
        lang: Some("json".to_owned()),
        title,
        start_line: None,
        content,
        truncated,
        omitted_lines,
    }
}

fn clamped_markdown_block(content: &str) -> DisplayBlock {
    let (clamped, truncated, omitted_lines) =
        truncate_display_text(content, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
    DisplayBlock::Markdown {
        title: None,
        content: clamped,
        truncated,
        omitted_lines,
    }
}

fn extract_collapsed_error_fast(
    call: ToolCallView<'_>,
    badge: Option<&HeaderBadge<'_>>,
    max_width: usize,
) -> Option<String> {
    let ToolCallStatus::Error(err) = call.status else {
        return None;
    };

    let badge_w = match badge {
        Some(HeaderBadge::Text(label, _)) => label.width(),
        Some(HeaderBadge::Diff(_)) | None => 0,
    };
    let line_budget = max_width.max(badge_w);

    let blocks = call.display.map_or(&[][..], |d| d.blocks.as_slice());
    let excerpt = blocks
        .iter()
        .find_map(|block| match block {
            DisplayBlock::Text {
                content,
                is_error: true,
                ..
            } => first_non_empty_sanitized_line(content, line_budget),
            _ => None,
        })
        .or_else(|| {
            blocks.iter().find_map(|block| match block {
                DisplayBlock::Text { content, .. }
                | DisplayBlock::Code { content, .. }
                | DisplayBlock::Markdown { content, .. } => {
                    first_non_empty_sanitized_line(content, line_budget)
                }
                DisplayBlock::Diff { .. } | DisplayBlock::Fields { .. } => None,
            })
        })
        .or_else(|| first_non_empty_sanitized_line(err, line_budget))?;

    if let Some(HeaderBadge::Text(label, _)) = badge
        && excerpt.eq_ignore_ascii_case(label)
    {
        return None;
    }

    Some(excerpt)
}

fn first_non_empty_sanitized_line(text: &str, max_width: usize) -> Option<String> {
    text.lines()
        .find_map(|line| sanitize_single_line_bounded(line, max_width).map(|(clean, _)| clean))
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

    let marker = parts.marker;
    let marker_str = fold_marker_prefix(marker);
    let marker_w = marker_str.width();
    if marker_w >= width {
        return Line::from(Span::styled(
            truncate_to_width(marker, width, ascii),
            parts.marker_style,
        ));
    }

    let after_marker = width - marker_w;
    let icon = parts.icon;
    let icon_prefix = format!("{icon} ");
    let icon_prefix_w = icon_prefix.width();
    let name = sanitize_body_line(parts.name);
    let prefix_w = header_prefix_width(marker, icon, &name);
    let name_style = parts.header_style.add_modifier(Modifier::BOLD);

    if prefix_w >= width {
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

    let target = parts.target.map(sanitize_body_line);
    let min_target_cost = target
        .as_deref()
        .map_or(0, |t| 1 + t.width().min(MIN_TARGET_COLS));
    let (remaining, include_badge_intact, include_duration) = reserve_header_extras(
        width - prefix_w,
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

pub(super) fn fold_marker_gap_width(marker: &str) -> usize {
    let rail = usize::from(CHROME_LEFT_RAIL);
    let marker_w = marker.width();
    if marker_w < rail { rail - marker_w } else { 1 }
}

pub(super) fn fold_marker_icon_col(marker: &str) -> usize {
    marker.width() + fold_marker_gap_width(marker)
}

pub(super) fn fold_marker_prefix(marker: &str) -> String {
    let gap = " ".repeat(fold_marker_gap_width(marker));
    format!("{marker}{gap}")
}

fn header_prefix_width(marker: &str, icon: &str, clean_name: &str) -> usize {
    fold_marker_icon_col(marker) + icon.width() + 1 + clean_name.width()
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

fn render_collapsed_error_line(
    out: &mut Vec<Line<'static>>,
    excerpt: &str,
    marker: &str,
    width: usize,
    theme: &Theme,
    ascii: bool,
) {
    let icon_col = fold_marker_icon_col(marker);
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
    let indent = if gutter_ctx.gutter.content.is_empty() {
        Vec::new()
    } else {
        vec![gutter_ctx.gutter.clone()]
    };
    let options = WrapOptions::new(gutter_ctx.width)
        .initial_indent(indent.clone())
        .subsequent_indent(indent)
        .hanging_indent(hanging_indent);
    out.extend(wrap_owned_line(line, &options));
}

pub(super) fn push_truncated_notice(
    out: &mut Vec<Line<'static>>,
    omitted_lines: Option<usize>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let ellipsis = ellipsis_str(gutter_ctx.ascii);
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
