//! Dual-mode TUI statusline: built-in configurable segments and external ANSI command mode.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write as _};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
pub use ox_core::config::{
    ContextThresholds, SegmentStyle, StatusLineConfig, StatusLineStyle, StatusSegment,
    StatusSegmentKind, StatusSegmentRef,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr as _;

use crate::app::{App, AppStatus};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;
use crate::style::theme::{RenderCtx, Theme, resolve_segment_style};

mod pill;
mod plain;
mod powerline;

/// Maximum number of lines rendered from an external `statusline.command`.
pub const MAX_EXTERNAL_STATUSLINE_LINES: usize = 4;

/// Workspace metadata passed to external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInput {
    /// Active working directory path.
    pub current_dir: String,
}

/// Model metadata passed to external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInput {
    /// Active model identifier.
    pub id: String,
    /// Human-friendly model display name compatible with Claude Code statusline scripts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// Context window usage passed to external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInput {
    /// Latest-turn context tokens used.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    pub window_size: Option<u64>,
}

/// Token usage snapshot inside [`StatusLineContextWindowInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineCurrentUsageInput {
    /// Latest-turn context tokens used.
    pub input_tokens: u64,
}

/// Context window usage compatible with Claude Code statusline scripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineContextWindowInput {
    /// Maximum context window size in tokens.
    pub context_window_size: u64,
    /// Latest-turn token usage inside the active context window.
    pub current_usage: StatusLineCurrentUsageInput,
}

/// JSON payload written to stdin of external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineInput {
    /// Active working directory path.
    pub cwd: String,
    /// Workspace details compatible with Claude Code statusline scripts.
    pub workspace: WorkspaceInput,
    /// Active model details.
    pub model: ModelInput,
    /// Context usage details.
    pub context: ContextInput,
    /// Context window details compatible with Claude Code statusline scripts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<StatusLineContextWindowInput>,
    /// Current agent status (`idle`, `thinking`, `streaming`, or `tool:<name>`).
    pub status: String,
}

/// Runs an external statusline command, passing `input` as JSON on stdin and returning stdout.
///
/// # Errors
///
/// Returns an error if `command` is empty, spawning fails, writing stdin fails, or the command
/// exits with a non-zero status.
pub fn run_statusline_command(command: &[String], input: &StatusLineInput) -> Result<String> {
    let Some((program, args)) = command.split_first() else {
        bail!("statusline command cannot be empty");
    };

    let payload = serde_json::to_vec(input).context("serialize statusline input")?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawn statusline command `{program}`"))?;

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(&payload)
        && err.kind() != ErrorKind::BrokenPipe
    {
        return Err(err).with_context(|| format!("write stdin to `{program}`"));
    }

    let output = child
        .wait_with_output()
        .with_context(|| format!("wait for statusline command `{program}`"))?;

    if !output.status.success() {
        bail!(
            "statusline command `{program}` exited with {}",
            output.status
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

/// Snapshot of UI state passed to statusline rendering helpers.
#[derive(Debug, Clone)]
pub struct StatusContext<'a> {
    /// Active wire model identifier.
    pub model: &'a str,
    /// Human-friendly model display name shown in the built-in statusline.
    pub model_display: &'a str,
    /// Active working directory path, if configured.
    pub cwd: Option<&'a str>,
    /// Latest-turn context tokens used.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    pub context_window: Option<u64>,
    /// Current agent activity state.
    pub status: &'a AppStatus,
    /// Whether collapsible tool details are expanded.
    pub expanded: bool,
    /// Available statusline width in terminal cells.
    pub width: u16,
    /// Separator placed between adjacent statusline segments.
    pub separator: &'a str,
    /// Whether ASCII-only fallback glyphs should be used instead of Unicode/Powerline symbols.
    pub ascii: bool,
    /// Whether Nerd Font glyphs are active in the current glyph preset.
    pub nerd: bool,
    /// Cached stdout from an external statusline command, if any.
    pub external_output: Option<&'a str>,
    /// Cached stdout values for configured [`StatusSegment::Command`] entries.
    pub command_outputs: &'a BTreeMap<Vec<String>, String>,
}

impl<'a> StatusContext<'a> {
    /// Builds a [`StatusContext`] from `app`, `ctx`, and `width`.
    #[must_use]
    pub fn from_app(app: &'a App, ctx: RenderCtx<'_>, width: u16) -> Self {
        Self {
            model: app.model(),
            model_display: app.model_display_name(),
            cwd: app.cwd(),
            used_tokens: app.latest_context_tokens(),
            context_window: app.context_window(),
            status: app.status(),
            expanded: ctx.expanded,
            width,
            separator: app.tui_config().glyphs.status_separator.as_str(),
            ascii: app.tui_config().glyphs.is_ascii(),
            nerd: app.tui_config().glyphs.is_nerd(),
            external_output: app.external_statusline(),
            command_outputs: app.command_segment_outputs(),
        }
    }

    /// Converts this snapshot into the JSON payload expected by external statusline commands.
    #[must_use]
    pub fn to_input(&self) -> StatusLineInput {
        let cwd = self.cwd.map_or_else(
            || {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            },
            str::to_owned,
        );
        let status = match self.status {
            AppStatus::Idle => "idle".to_owned(),
            AppStatus::Thinking => "thinking".to_owned(),
            AppStatus::Streaming => "streaming".to_owned(),
            AppStatus::RunningTool(name) => format!("tool:{name}"),
        };
        let display_name = (!self.model_display.is_empty()).then(|| self.model_display.to_owned());
        let context_window =
            self.context_window
                .map(|context_window_size| StatusLineContextWindowInput {
                    context_window_size,
                    current_usage: StatusLineCurrentUsageInput {
                        input_tokens: self.used_tokens,
                    },
                });
        StatusLineInput {
            cwd: cwd.clone(),
            workspace: WorkspaceInput { current_dir: cwd },
            model: ModelInput {
                id: self.model.to_owned(),
                display_name,
            },
            context: ContextInput {
                used_tokens: self.used_tokens,
                window_size: self.context_window,
            },
            context_window,
            status,
        }
    }
}

/// Computes the vertical row height required for the active statusline mode.
///
/// Built-in single-line styles always return `1`. Active external `statusline.command` output
/// sizes to its line count, clamped to `1..=MAX_EXTERNAL_STATUSLINE_LINES`.
#[must_use]
pub(crate) fn statusline_height(app: &App) -> u16 {
    if app.statusline().command.is_some()
        && let Some(raw) = app.external_statusline()
    {
        let count = split_external_lines(raw).len().max(1);
        return u16::try_from(count).unwrap_or(1);
    }
    1
}

/// Renders the statusline for `app` into `area`.
pub fn render_statusline(app: &App, ctx: RenderCtx<'_>, frame: &mut Frame, area: Rect) {
    let mut unused_hits = HitMap::default();
    render_statusline_with_hits(app, ctx, frame, area, &mut unused_hits);
}

pub(crate) fn render_statusline_with_hits(
    app: &App,
    ctx: RenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let (lines, hit_spans) = build_statusline_lines_with_hits(app, ctx, area.width);
    if area.height > 0 {
        for span in hit_spans {
            let rect = Rect::new(area.x.saturating_add(span.col), area.y, span.width, 1)
                .intersection(area);
            hits.push(rect, span.target);
        }
    }
    let uses_external = app.statusline().command.is_some() && app.external_statusline().is_some();
    let bar_style = if !uses_external && app.statusline().style == StatusLineStyle::Pill {
        pill::track_style(ctx.theme)
    } else {
        ctx.theme.chrome.status_bar
    };
    let widget = Paragraph::new(lines).style(bar_style);
    frame.render_widget(widget, area);
}

/// Builds a single Ratatui [`Line`] for the current statusline mode and state.
///
/// For multi-line external command output, returns the first line. Use [`build_statusline_lines`]
/// to inspect all rendered lines.
#[must_use]
pub fn build_statusline(app: &App, ctx: RenderCtx<'_>, width: u16) -> Line<'static> {
    build_statusline_lines_with_hits(app, ctx, width)
        .0
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// Builds all Ratatui [`Line`]s for the current statusline mode and state.
#[must_use]
pub fn build_statusline_lines(app: &App, ctx: RenderCtx<'_>, width: u16) -> Vec<Line<'static>> {
    build_statusline_lines_with_hits(app, ctx, width).0
}

fn build_statusline_lines_with_hits(
    app: &App,
    ctx: RenderCtx<'_>,
    width: u16,
) -> (Vec<Line<'static>>, Vec<StatusHitSpan>) {
    let status_ctx = StatusContext::from_app(app, ctx, width);
    if app.statusline().command.is_some()
        && let Some(raw) = status_ctx.external_output
    {
        let lines = parse_ansi_lines(raw);
        let lines = if lines.is_empty() {
            vec![Line::default()]
        } else {
            lines
        };
        return (lines, Vec::new());
    }
    let (line, hits) = render_segment_statusline(app.statusline(), &status_ctx, ctx.theme);
    (vec![line], hits)
}

fn render_segment_statusline(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> (Line<'static>, Vec<StatusHitSpan>) {
    match config.style {
        StatusLineStyle::Pill => pill::render_pill_bar(config, ctx, theme),
        StatusLineStyle::Plain => plain::render_plain_bar(config, ctx, theme),
        StatusLineStyle::Powerline => powerline::render_powerline_bar(config, ctx, theme),
    }
}

#[derive(Clone, Copy)]
struct StatusHitSpan {
    col: u16,
    width: u16,
    target: HitTarget,
}

#[derive(Clone, Copy)]
struct RightAlignOpts {
    width: u16,
    trailing_pad: usize,
    min_gap: usize,
    gap_style: Option<Style>,
}

const MIN_TRUNCATED_LABEL_WIDTH: usize = 4;

struct SegmentSlot<T> {
    label: String,
    overhead: usize,
    can_truncate: bool,
    drop_priority: u8,
    interactive: Option<HitTarget>,
    payload: T,
}

#[derive(Clone, Copy)]
struct FitBudget {
    available: usize,
    sep_width: usize,
    min_gap: usize,
    ascii: bool,
}

fn segment_can_truncate(segment: &StatusSegment) -> bool {
    matches!(
        segment.kind_ref(),
        StatusSegmentRef::Model | StatusSegmentRef::Command(_)
    )
}

fn segment_drop_priority(segment: &StatusSegment) -> u8 {
    match segment.kind_ref() {
        StatusSegmentRef::Model => 0,
        StatusSegmentRef::Context | StatusSegmentRef::Status | StatusSegmentRef::Command(_) => 1,
        StatusSegmentRef::Expanded => 2,
    }
}

fn segment_interactive(segment: &StatusSegment) -> Option<HitTarget> {
    match segment.kind_ref() {
        StatusSegmentRef::Expanded => Some(HitTarget::StatuslineToggleExpand),
        StatusSegmentRef::Model
        | StatusSegmentRef::Context
        | StatusSegmentRef::Status
        | StatusSegmentRef::Command(_) => None,
    }
}

fn resolved_segment_override(segment: &StatusSegment, theme: &Theme) -> Option<Style> {
    let theme_override = match segment.kind_ref() {
        StatusSegmentRef::Model => theme.statusline.model,
        StatusSegmentRef::Expanded => theme.statusline.expanded,
        StatusSegmentRef::Command(_) => theme.statusline.command,
        StatusSegmentRef::Context | StatusSegmentRef::Status => None,
    };
    let segment_override = segment.style().map(resolve_segment_style);
    match (theme_override, segment_override) {
        (Some(theme_style), Some(seg_style)) => Some(theme_style.patch(seg_style)),
        (Some(theme_style), None) => Some(theme_style),
        (None, Some(seg_style)) => Some(seg_style),
        (None, None) => None,
    }
}

fn has_explicit_color(style: Option<Style>) -> bool {
    style.is_some_and(|s| s.fg.is_some() || s.bg.is_some())
}

fn parse_command_output(output: &str) -> Option<(String, Vec<Span<'static>>)> {
    let first_line = output.lines().next().unwrap_or_default().trim();
    if first_line.is_empty() {
        return None;
    }
    let parsed = parse_ansi_line(first_line);
    let plain: String = parsed.spans.iter().map(|s| s.content.as_ref()).collect();
    if plain.trim().is_empty() {
        return None;
    }
    let has_ansi_style = parsed.spans.iter().any(|s| s.style != Style::default());
    let spans = if has_ansi_style {
        parsed.spans
    } else {
        Vec::new()
    };
    Some((plain, spans))
}

fn render_label_spans(
    label: &str,
    ansi_spans: &[Span<'static>],
    base_style: Style,
    modifier_override: Option<Style>,
) -> Vec<Span<'static>> {
    if ansi_spans.is_empty() {
        return vec![Span::styled(label.to_owned(), base_style)];
    }
    let mut out = Vec::new();
    let mut label_chars = label.chars().peekable();
    let mut truncated = false;
    for span in ansi_spans {
        let mut chunk = String::new();
        for ch in span.content.chars() {
            if label_chars.peek() == Some(&ch) {
                chunk.push(ch);
                _ = label_chars.next();
            } else {
                truncated = true;
                break;
            }
        }
        if !chunk.is_empty() {
            out.push(Span::styled(
                chunk,
                merge_ansi_style(base_style, span.style, modifier_override),
            ));
        }
        if truncated || label_chars.peek().is_none() {
            break;
        }
    }
    let tail: String = label_chars.collect();
    if !tail.is_empty() {
        out.push(Span::styled(
            tail,
            merge_ansi_style(base_style, Style::default(), modifier_override),
        ));
    }
    out
}

fn merge_ansi_style(
    base_style: Style,
    ansi_style: Style,
    modifier_override: Option<Style>,
) -> Style {
    let style = base_style.patch(ansi_style);
    match modifier_override {
        Some(ov) => style.patch(ov),
        None => style,
    }
}

fn group_width<T>(items: &[SegmentSlot<T>], sep_width: usize) -> usize {
    if items.is_empty() {
        return 0;
    }
    let content: usize = items.iter().map(|i| i.label.width() + i.overhead).sum();
    content + sep_width.saturating_mul(items.len() - 1)
}

fn combined_width<T>(
    left: &[SegmentSlot<T>],
    right: &[SegmentSlot<T>],
    budget: FitBudget,
) -> usize {
    let lw = group_width(left, budget.sep_width);
    let rw = group_width(right, budget.sep_width);
    if !left.is_empty() && !right.is_empty() {
        lw + budget.min_gap + rw
    } else {
        lw + rw
    }
}

fn fit_status_segments<T>(
    left: &mut Vec<SegmentSlot<T>>,
    right: &mut Vec<SegmentSlot<T>>,
    budget: FitBudget,
) {
    if budget.available == 0 {
        left.clear();
        right.clear();
        return;
    }
    if combined_width(left, right, budget) <= budget.available {
        return;
    }

    while combined_width(left, right, budget) > budget.available && !right.is_empty() {
        if left.is_empty() && right.len() == 1 {
            break;
        }
        if let Some((drop_idx, _)) = right
            .iter()
            .enumerate()
            .max_by_key(|(idx, slot)| (slot.drop_priority, *idx))
        {
            right.remove(drop_idx);
        }
    }

    if combined_width(left, right, budget) <= budget.available {
        return;
    }

    let primary = if left.is_empty() { right } else { left };

    while primary.len() > 1 {
        let current = group_width(primary, budget.sep_width);
        if current <= budget.available {
            return;
        }
        let total_reducible: usize = primary
            .iter()
            .filter(|slot| slot.can_truncate)
            .map(|slot| slot.label.width().saturating_sub(MIN_TRUNCATED_LABEL_WIDTH))
            .sum();
        if current.saturating_sub(total_reducible) <= budget.available {
            break;
        }
        if let Some((drop_idx, _)) = primary
            .iter()
            .enumerate()
            .max_by_key(|(idx, slot)| (slot.drop_priority, *idx))
        {
            primary.remove(drop_idx);
        }
    }

    if primary.len() > 1 {
        for idx in 0..primary.len() {
            let current = group_width(primary, budget.sep_width);
            if current <= budget.available {
                return;
            }
            let slot = &mut primary[idx];
            if !slot.can_truncate {
                continue;
            }
            let label_w = slot.label.width();
            if label_w <= MIN_TRUNCATED_LABEL_WIDTH {
                continue;
            }
            let overflow = current - budget.available;
            let reducible = label_w - MIN_TRUNCATED_LABEL_WIDTH;
            let target = label_w - overflow.min(reducible);
            slot.label = truncate_to_width(&slot.label, target, budget.ascii);
        }
    } else if primary.len() == 1 && group_width(primary, budget.sep_width) > budget.available {
        if primary[0].overhead >= budget.available {
            primary.clear();
        } else {
            let max_label = budget.available - primary[0].overhead;
            primary[0].label = truncate_to_width(&primary[0].label, max_label, budget.ascii);
        }
    }
}

const DARK_CONTRAST_FG: Color = Color::Rgb(0x1e, 0x1e, 0x2e);
const LIGHT_CONTRAST_FG: Color = Color::Rgb(0xef, 0xf1, 0xf5);

fn relative_luminance(r: u8, g: u8, b: u8) -> f64 {
    fn linearize(channel: u8) -> f64 {
        let s = f64::from(channel) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linearize(r) + 0.7152 * linearize(g) + 0.0722 * linearize(b)
}

fn contrast_fg_for(bg: Color, preferred: Option<Color>) -> Color {
    match bg {
        Color::Rgb(r, g, b) => {
            let needs_dark = relative_luminance(r, g, b) > 0.35;
            if let Some(pref @ Color::Rgb(pr, pg, pb)) = preferred {
                let pref_is_dark = relative_luminance(pr, pg, pb) <= 0.179;
                if pref_is_dark == needs_dark {
                    return pref;
                }
            }
            if needs_dark {
                DARK_CONTRAST_FG
            } else {
                LIGHT_CONTRAST_FG
            }
        }
        Color::Black | Color::Blue | Color::Red | Color::Magenta | Color::DarkGray => Color::White,
        _ => Color::Black,
    }
}

fn append_right_aligned(
    spans: &mut Vec<Span<'static>>,
    right_spans: Vec<Span<'static>>,
    opts: RightAlignOpts,
) -> usize {
    let left_width: usize = spans.iter().map(Span::width).sum();
    if right_spans.is_empty() {
        return left_width;
    }
    let right_width: usize = right_spans.iter().map(Span::width).sum();
    let total = usize::from(opts.width);
    let pad = total
        .saturating_sub(left_width)
        .saturating_sub(right_width)
        .saturating_sub(opts.trailing_pad);
    let gap_len = pad.max(opts.min_gap);
    if gap_len > 0 {
        let gap = " ".repeat(gap_len);
        spans.push(match opts.gap_style {
            Some(style) => Span::styled(gap, style),
            None => Span::raw(gap),
        });
    }
    spans.extend(right_spans);
    left_width.saturating_add(gap_len)
}

fn shift_hit_spans(spans: &mut [StatusHitSpan], offset: usize) {
    let offset_u16 = u16::try_from(offset).unwrap_or(u16::MAX);
    for span in spans {
        span.col = span.col.saturating_add(offset_u16);
    }
}

fn context_tier_style(pct: u64, thresholds: ContextThresholds, theme: &Theme) -> Style {
    if pct >= u64::from(thresholds.error_pct) {
        theme.tool.error
    } else if pct >= u64::from(thresholds.warn_pct) {
        theme.tool.running
    } else {
        theme.tool.ok
    }
}

fn format_tokens_k(tokens: u64) -> String {
    if tokens == 0 {
        return "0k".to_owned();
    }
    if tokens.is_multiple_of(1000) {
        return format!("{}k", tokens / 1000);
    }
    let whole = tokens / 1000;
    let tenths = (tokens % 1000) / 100;
    if whole >= 10 || tenths == 0 {
        format!("{whole}k")
    } else {
        format!("{whole}.{tenths}k")
    }
}

fn split_external_lines(input: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = input.lines().collect();
    lines.truncate(MAX_EXTERNAL_STATUSLINE_LINES);
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

fn parse_single_ansi_line(line: &str) -> Line<'static> {
    ansi_to_tui::IntoText::into_text(&line)
        .ok()
        .and_then(|text| text.lines.into_iter().next())
        .unwrap_or_else(|| Line::raw(line.to_owned()))
}

/// Parses the first line of an ANSI SGR-styled string into a Ratatui [`Line`].
///
/// Supports 16-color, 256-color, and 24-bit RGB foreground and background codes, plus standard SGR
/// modifiers and resets. Falls back to raw text if ANSI parsing fails.
#[must_use]
pub fn parse_ansi_line(input: &str) -> Line<'static> {
    let first_line = input.lines().next().unwrap_or_default();
    parse_single_ansi_line(first_line)
}

/// Parses up to [`MAX_EXTERNAL_STATUSLINE_LINES`] ANSI SGR-styled lines into Ratatui [`Line`]s.
///
/// Drops empty trailing lines and falls back to raw text per line if ANSI parsing fails.
#[must_use]
pub fn parse_ansi_lines(input: &str) -> Vec<Line<'static>> {
    split_external_lines(input)
        .into_iter()
        .map(parse_single_ansi_line)
        .collect()
}

#[cfg(test)]
mod tests;
