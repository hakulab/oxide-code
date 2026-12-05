//! Dual-mode TUI statusline: built-in configurable segments and external ANSI command mode.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write as _};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde::{Deserialize, Serialize};

pub use ox_core::config::{ContextThresholds, StatusLineConfig, StatusLineStyle, StatusSegment};

use crate::app::{App, AppStatus};
use crate::style::theme::{RenderCtx, Theme};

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
}

/// Context window usage passed to external statusline commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInput {
    /// Latest-turn context tokens used.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    pub window_size: Option<u64>,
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
        StatusLineInput {
            cwd: cwd.clone(),
            workspace: WorkspaceInput { current_dir: cwd },
            model: ModelInput {
                id: self.model.to_owned(),
            },
            context: ContextInput {
                used_tokens: self.used_tokens,
                window_size: self.context_window,
            },
            status,
        }
    }
}

/// Renders the statusline for `app` into `area`.
pub fn render_statusline(app: &App, ctx: RenderCtx<'_>, frame: &mut Frame, area: Rect) {
    let line = build_statusline(app, ctx, area.width);
    let widget = Paragraph::new(line).style(ctx.theme.chrome.status_bar);
    frame.render_widget(widget, area);
}

/// Builds a single Ratatui [`Line`] for the current statusline mode and state.
#[must_use]
pub fn build_statusline(app: &App, ctx: RenderCtx<'_>, width: u16) -> Line<'static> {
    let status_ctx = StatusContext::from_app(app, ctx, width);
    if app.statusline().command.is_some()
        && let Some(raw) = status_ctx.external_output
    {
        return parse_ansi_line(raw);
    }
    render_segment_statusline(app.statusline(), &status_ctx, ctx.theme)
}

fn render_segment_statusline(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    match config.style {
        StatusLineStyle::Pill => render_pill_bar(config, ctx, theme),
        StatusLineStyle::Plain => render_plain_bar(config, ctx, theme),
        StatusLineStyle::Powerline => render_powerline_bar(config, ctx, theme),
    }
}

#[derive(Clone, Copy)]
struct RightAlignOpts {
    width: u16,
    trailing_pad: usize,
    min_gap: usize,
    gap_style: Option<Style>,
}

struct SegmentRenderCtx<'a> {
    thresholds: ContextThresholds,
    ctx: &'a StatusContext<'a>,
    theme: &'a Theme,
    separator: &'a str,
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
            let needs_dark = relative_luminance(r, g, b) > 0.179;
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
) {
    if right_spans.is_empty() {
        return;
    }
    let left_width: usize = spans.iter().map(Span::width).sum();
    let right_width: usize = right_spans.iter().map(Span::width).sum();
    let total = usize::from(opts.width);
    let pad = total
        .saturating_sub(left_width)
        .saturating_sub(right_width)
        .saturating_sub(opts.trailing_pad);
    let gap = " ".repeat(pad.max(opts.min_gap));
    spans.push(match opts.gap_style {
        Some(style) => Span::styled(gap, style),
        None => Span::raw(gap),
    });
    spans.extend(right_spans);
}

fn render_pill_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let bar_style = theme.chrome.status_bar;
    let mut spans = render_pill_group(&config.left, config.context_thresholds, ctx, theme);
    let right_spans = render_pill_group(&config.right, config.context_thresholds, ctx, theme);

    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap: 1,
            gap_style: Some(bar_style),
        },
    );

    Line::from(spans)
}

fn render_pill_group(
    segments: &[StatusSegment],
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let bar_style = theme.chrome.status_bar;
    let mut out = Vec::new();
    let mut first = true;

    for segment in segments {
        let Some((label, pill_bg, body_style)) =
            render_pill_segment(segment, thresholds, ctx, theme)
        else {
            continue;
        };
        if !first {
            out.push(Span::styled(" ", bar_style));
        }
        if ctx.ascii {
            let cap_style = bar_style.patch(theme.chrome.muted);
            out.push(Span::styled("[", cap_style));
            out.push(Span::styled(label, body_style));
            out.push(Span::styled("]", cap_style));
        } else if let Some(bg) = pill_bg {
            let cap_style = bar_style.fg(bg);
            out.push(Span::styled("\u{e0b6}", cap_style));
            out.push(Span::styled(label, body_style));
            out.push(Span::styled("\u{e0b4}", cap_style));
        } else {
            out.push(Span::styled(label, body_style));
        }
        first = false;
    }

    out
}

fn pill_body_style(
    bg: Option<Color>,
    fg: Option<Color>,
    bold: bool,
    fallback: Style,
) -> (Option<Color>, Style) {
    let Some(bg) = bg else {
        let style = if bold {
            fallback.add_modifier(Modifier::BOLD)
        } else {
            fallback
        };
        return (None, style);
    };
    let mut style = Style::default().bg(bg).fg(contrast_fg_for(bg, fg));
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    (Some(bg), style)
}

fn render_pill_segment(
    segment: &StatusSegment,
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Option<(String, Option<ratatui::style::Color>, Style)> {
    match segment {
        StatusSegment::Model => Some(render_pill_model(ctx, theme)),
        StatusSegment::Context => Some(render_pill_context(thresholds, ctx, theme)),
        StatusSegment::Expanded => render_pill_expanded(ctx, theme),
        StatusSegment::Status => render_pill_status(ctx, theme),
        StatusSegment::Command(cmd) => render_pill_command(cmd, ctx, theme),
    }
}

fn render_pill_model(
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> (String, Option<ratatui::style::Color>, Style) {
    let label = if ctx.ascii {
        ctx.model_display.to_owned()
    } else {
        format!("◆ {}", ctx.model_display)
    };
    let (bg, style) = pill_body_style(
        theme.overlay.selected.bg,
        theme.overlay.selected.fg,
        true,
        theme.chrome.status_bar,
    );
    (label, bg, style)
}

fn render_pill_expanded(
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Option<(String, Option<ratatui::style::Color>, Style)> {
    let bar_style = theme.chrome.status_bar;
    ctx.expanded.then(|| {
        let label = if ctx.ascii {
            "expanded".to_owned()
        } else {
            "▾ expanded".to_owned()
        };
        let (bg, style) = pill_body_style(theme.chrome.border.fg, bar_style.fg, false, bar_style);
        (label, bg, style)
    })
}

fn render_pill_command(
    cmd: &[String],
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Option<(String, Option<ratatui::style::Color>, Style)> {
    let bar_style = theme.chrome.status_bar;
    let output = ctx.command_outputs.get(cmd)?;
    let first_line = output.lines().next().unwrap_or_default().trim();
    if first_line.is_empty() {
        None
    } else {
        let (bg, style) = pill_body_style(theme.chrome.border.fg, bar_style.fg, false, bar_style);
        Some((first_line.to_owned(), bg, style))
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

fn render_pill_context(
    thresholds: ContextThresholds,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> (String, Option<ratatui::style::Color>, Style) {
    let bar_style = theme.chrome.status_bar;
    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let seg_style = context_tier_style(pct, thresholds, theme);
        let label = if ctx.ascii {
            format!("{pct}%")
        } else {
            format!("◐ {pct}%")
        };
        let (bg, style) =
            pill_body_style(seg_style.fg, theme.overlay.selected.fg, false, seg_style);
        (label, bg, style)
    } else {
        let used = format_tokens_k(ctx.used_tokens);
        let label = if ctx.ascii {
            used
        } else {
            format!("◐ {used}")
        };
        let (bg, style) = pill_body_style(theme.chrome.border.fg, bar_style.fg, false, bar_style);
        (label, bg, style)
    }
}

fn render_pill_status(
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Option<(String, Option<ratatui::style::Color>, Style)> {
    let (label, seg_style) = match ctx.status {
        AppStatus::Idle => return None,
        AppStatus::Thinking => (
            if ctx.ascii {
                "thinking".to_owned()
            } else {
                "◌ thinking".to_owned()
            },
            theme.tool.running,
        ),
        AppStatus::Streaming => (
            if ctx.ascii {
                "streaming".to_owned()
            } else {
                "▸ streaming".to_owned()
            },
            theme.tool.ok,
        ),
        AppStatus::RunningTool(name) => (
            if ctx.ascii {
                name.clone()
            } else {
                format!("› {name}")
            },
            theme.tool.running,
        ),
    };
    let (bg, style) = pill_body_style(seg_style.fg, theme.overlay.selected.fg, false, seg_style);
    Some((label, bg, style))
}

fn render_plain_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let seg_ctx = SegmentRenderCtx {
        thresholds: config.context_thresholds,
        ctx,
        theme,
        separator: ctx.separator,
    };
    let mut spans = render_segments(&config.left, &seg_ctx);
    let right_spans = render_segments(&config.right, &seg_ctx);

    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap: 2,
            gap_style: None,
        },
    );

    Line::from(spans)
}

fn render_powerline_bar(
    config: &StatusLineConfig,
    ctx: &StatusContext<'_>,
    theme: &Theme,
) -> Line<'static> {
    let seg_ctx = SegmentRenderCtx {
        thresholds: config.context_thresholds,
        ctx,
        theme,
        separator: "",
    };
    let left_items: Vec<Span<'static>> = config
        .left
        .iter()
        .filter_map(|seg| render_segment(seg, &seg_ctx))
        .collect();
    let right_items: Vec<Span<'static>> = config
        .right
        .iter()
        .filter_map(|seg| render_segment(seg, &seg_ctx))
        .collect();

    let left_chevron = if ctx.ascii { ">" } else { "\u{e0b0}" };
    let right_chevron = if ctx.ascii { "<" } else { "\u{e0b2}" };

    let mut spans = build_powerline_left(&left_items, left_chevron, theme);
    let right_spans = build_powerline_right(&right_items, right_chevron, theme);
    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 0,
            min_gap: 1,
            gap_style: Some(theme.chrome.status_bar),
        },
    );

    Line::from(spans)
}

fn powerline_pill_style(index: usize, theme: &Theme) -> Style {
    if index.is_multiple_of(2) {
        theme.overlay.selected
    } else {
        theme.chrome.status_bar
    }
}

fn apply_pill_bg(span: &Span<'static>, pill_style: Style, theme: &Theme) -> Span<'static> {
    let mut style = match pill_style.bg {
        Some(bg) => span.style.bg(bg),
        None => span.style,
    };
    if let Some(bg) = pill_style.bg
        && pill_style.bg == theme.overlay.selected.bg
    {
        style = style.fg(contrast_fg_for(bg, theme.overlay.selected.fg));
    }
    Span::styled(span.content.clone(), style)
}

fn chevron_style(from_style: Style, to_style: Style) -> Style {
    let mut style = Style::default();
    if let Some(fg) = from_style.bg {
        style = style.fg(fg);
    }
    if let Some(bg) = to_style.bg {
        style = style.bg(bg);
    }
    style
}

fn build_powerline_left(
    items: &[Span<'static>],
    chevron: &'static str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let pill = powerline_pill_style(idx, theme);
        let next_bg = if idx + 1 < items.len() {
            powerline_pill_style(idx + 1, theme)
        } else {
            theme.chrome.status_bar
        };
        out.push(Span::styled(" ", pill));
        out.push(apply_pill_bg(item, pill, theme));
        out.push(Span::styled(" ", pill));
        out.push(Span::styled(chevron, chevron_style(pill, next_bg)));
    }
    out
}

fn build_powerline_right(
    items: &[Span<'static>],
    chevron: &'static str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let pill = powerline_pill_style(idx, theme);
        let prev_bg = if idx > 0 {
            powerline_pill_style(idx - 1, theme)
        } else {
            theme.chrome.status_bar
        };
        out.push(Span::styled(chevron, chevron_style(pill, prev_bg)));
        out.push(Span::styled(" ", pill));
        out.push(apply_pill_bg(item, pill, theme));
        out.push(Span::styled(" ", pill));
    }
    out
}

fn render_segments(
    segments: &[StatusSegment],
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut first = true;

    for segment in segments {
        let Some(span) = render_segment(segment, seg_ctx) else {
            continue;
        };
        if !first {
            out.push(Span::styled(
                seg_ctx.separator.to_owned(),
                seg_ctx.theme.chrome.muted,
            ));
        }
        out.push(span);
        first = false;
    }

    out
}

fn render_segment(
    segment: &StatusSegment,
    seg_ctx: &SegmentRenderCtx<'_>,
) -> Option<Span<'static>> {
    let ctx = seg_ctx.ctx;
    let theme = seg_ctx.theme;
    match segment {
        StatusSegment::Model => {
            let mut style = Style::default().add_modifier(Modifier::BOLD);
            if let Some(fg) = theme
                .chrome
                .border_focused
                .fg
                .or(theme.chrome.status_bar.fg)
            {
                style = style.fg(fg);
            }
            Some(Span::styled(ctx.model_display.to_owned(), style))
        }

        StatusSegment::Context => Some(render_context_segment(seg_ctx)),

        StatusSegment::Expanded => ctx
            .expanded
            .then(|| Span::styled("expanded", theme.chrome.muted)),

        StatusSegment::Status => match ctx.status {
            AppStatus::Idle => None,
            AppStatus::Thinking => Some(Span::styled("thinking", theme.tool.running)),
            AppStatus::Streaming => Some(Span::styled("streaming", theme.tool.ok)),
            AppStatus::RunningTool(name) => Some(Span::styled(name.clone(), theme.tool.running)),
        },

        StatusSegment::Command(cmd) => {
            let output = ctx.command_outputs.get(cmd)?;
            let first_line = output.lines().next().unwrap_or_default().trim();
            if first_line.is_empty() {
                None
            } else {
                Some(Span::raw(first_line.to_owned()))
            }
        }
    }
}

fn render_context_segment(seg_ctx: &SegmentRenderCtx<'_>) -> Span<'static> {
    let ctx = seg_ctx.ctx;
    let theme = seg_ctx.theme;
    let used_label = format_tokens_k(ctx.used_tokens);

    if let Some(window) = ctx.context_window.filter(|&w| w > 0) {
        let pct = ctx.used_tokens.saturating_mul(100) / window;
        let style = context_tier_style(pct, seg_ctx.thresholds, theme);
        Span::styled(format!("Ctx: {pct}%"), style)
    } else {
        Span::styled(format!("Ctx: {used_label}"), theme.chrome.status_bar)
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

/// Parses the first line of an ANSI SGR-styled string into a Ratatui [`Line`].
///
/// Supports 16-color, 256-color, and 24-bit RGB foreground and background codes, plus standard
/// SGR modifiers and resets. Falls back to raw text if ANSI parsing fails.
#[must_use]
pub fn parse_ansi_line(input: &str) -> Line<'static> {
    let first_line = input.lines().next().unwrap_or_default();
    ansi_to_tui::IntoText::into_text(&first_line)
        .ok()
        .and_then(|text| text.lines.into_iter().next())
        .unwrap_or_else(|| Line::raw(first_line.to_owned()))
}

#[cfg(test)]
mod tests;
