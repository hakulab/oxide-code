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

mod pill;
mod powerline;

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
    let uses_external = app.statusline().command.is_some() && app.external_statusline().is_some();
    let bar_style = if !uses_external && app.statusline().style == StatusLineStyle::Pill {
        pill::track_style(ctx.theme)
    } else {
        ctx.theme.chrome.status_bar
    };
    let widget = Paragraph::new(line).style(bar_style);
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
        StatusLineStyle::Pill => pill::render_pill_bar(config, ctx, theme),
        StatusLineStyle::Plain => render_plain_bar(config, ctx, theme),
        StatusLineStyle::Powerline => powerline::render_powerline_bar(config, ctx, theme),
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

fn context_tier_style(pct: u64, thresholds: ContextThresholds, theme: &Theme) -> Style {
    if pct >= u64::from(thresholds.error_pct) {
        theme.tool.error
    } else if pct >= u64::from(thresholds.warn_pct) {
        theme.tool.running
    } else {
        theme.tool.ok
    }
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
    let left_spans = render_segments(&config.left, &seg_ctx);
    let right_spans = render_segments(&config.right, &seg_ctx);
    if left_spans.is_empty() && right_spans.is_empty() {
        return Line::default();
    }

    let mut spans = Vec::with_capacity(left_spans.len() + 1);
    spans.push(Span::raw(" "));
    spans.extend(left_spans);

    append_right_aligned(
        &mut spans,
        right_spans,
        RightAlignOpts {
            width: ctx.width,
            trailing_pad: 1,
            min_gap: 2,
            gap_style: None,
        },
    );

    Line::from(spans)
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
/// Supports 16-color, 256-color, and 24-bit RGB foreground and background codes, plus standard SGR
/// modifiers and resets. Falls back to raw text if ANSI parsing fails.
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
