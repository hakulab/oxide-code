//! Plugin-backed and external-command TUI statusline wire types and rendering.

mod config;

use std::io::{ErrorKind, Write as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use ox_core::process::ProcessGroupGuard;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app::{App, AppStatus};
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::Theme;

pub use self::config::StatusLineConfig;

/// Maximum number of lines rendered in the statusline bar.
pub const MAX_EXTERNAL_STATUSLINE_LINES: usize = 4;

/// Model metadata passed in [`StatusLineInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInput {
    /// Active wire model identifier.
    pub id: String,
    /// Human-friendly model display name, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// Context window usage passed in [`StatusLineInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInput {
    /// Latest-turn context tokens used.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    pub window_size: Option<u64>,
}

/// Serializable style slot passed inside [`ThemeInput`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeStyle {
    /// Foreground color (`#RRGGBB` hex or ANSI color name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    /// Background color (`#RRGGBB` hex or ANSI color name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    /// Bold text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
    /// Dim text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dim: Option<bool>,
    /// Italic text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
    /// Underlined text modifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlined: Option<bool>,
}

impl ThemeStyle {
    /// Converts a Ratatui [`Style`] into a wire [`ThemeStyle`].
    #[must_use]
    pub fn from_style(style: Style) -> Self {
        Self {
            fg: style.fg.and_then(format_color),
            bg: style.bg.and_then(format_color),
            bold: modifier_flag(style, Modifier::BOLD),
            dim: modifier_flag(style, Modifier::DIM),
            italic: modifier_flag(style, Modifier::ITALIC),
            underlined: modifier_flag(style, Modifier::UNDERLINED),
        }
    }
}

/// Semantic theme slots sent to `ox-plugin-statusline` and custom statusline commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeInput {
    /// Status bar background and default foreground.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_bar: Option<ThemeStyle>,
    /// Muted separator and secondary metadata style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<ThemeStyle>,
    /// Neutral border color used for neutral pill backgrounds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<ThemeStyle>,
    /// Focused border accent used for the plain model label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_focused: Option<ThemeStyle>,
    /// Highlighted selection style used for the primary model pill and alternating powerline pills.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<ThemeStyle>,
    /// Healthy / ok semantic color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_ok: Option<ThemeStyle>,
    /// Active / warning semantic color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_running: Option<ThemeStyle>,
    /// Error / critical semantic color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_error: Option<ThemeStyle>,
    /// Optional theme-level override for the `model` segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ThemeStyle>,
    /// Optional theme-level override for the `expanded` segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expanded: Option<ThemeStyle>,
    /// Optional theme-level override for `{ command = [...] }` segments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<ThemeStyle>,
}

impl ThemeInput {
    /// Builds a [`ThemeInput`] from the active TUI [`Theme`].
    #[must_use]
    pub fn from_theme(theme: &Theme) -> Self {
        Self {
            status_bar: Some(ThemeStyle::from_style(theme.chrome.status_bar)),
            muted: Some(ThemeStyle::from_style(theme.chrome.muted)),
            border: Some(ThemeStyle::from_style(theme.chrome.border)),
            border_focused: Some(ThemeStyle::from_style(theme.chrome.border_focused)),
            selected: Some(ThemeStyle::from_style(theme.overlay.selected)),
            tool_ok: Some(ThemeStyle::from_style(theme.tool.ok)),
            tool_running: Some(ThemeStyle::from_style(theme.tool.running)),
            tool_error: Some(ThemeStyle::from_style(theme.tool.error)),
            model: theme.statusline.model.map(ThemeStyle::from_style),
            expanded: theme.statusline.expanded.map(ThemeStyle::from_style),
            command: theme.statusline.command.map(ThemeStyle::from_style),
        }
    }
}

/// Glyph capabilities and separator settings passed in [`StatusLineInput`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlyphsInput {
    /// Whether ASCII-only fallback glyphs should be used.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ascii: bool,
    /// Whether Nerd Font icons are active.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nerd: bool,
    /// Separator placed between adjacent plain-mode segments.
    pub status_separator: String,
}

impl GlyphsInput {
    /// Builds a [`GlyphsInput`] from the resolved [`TuiGlyphsConfig`].
    #[must_use]
    pub fn from_glyphs(glyphs: &TuiGlyphsConfig) -> Self {
        Self {
            ascii: glyphs.is_ascii(),
            nerd: glyphs.is_nerd(),
            status_separator: glyphs.status_separator.clone(),
        }
    }
}

/// JSON payload sent to `ox-plugin-statusline` `render` calls and `statusline.command` stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineInput {
    /// Active working directory path.
    pub cwd: String,
    /// Active model details.
    pub model: ModelInput,
    /// Context usage details.
    pub context: ContextInput,
    /// Current agent status (`idle`, `thinking`, `streaming`, or `tool:<name>`).
    pub status: String,
    /// Available terminal width in display columns.
    pub width: u16,
    /// Whether collapsible tool outputs are currently expanded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expanded: bool,
    /// Semantic theme palette and optional statusline overrides.
    pub theme: ThemeInput,
    /// Glyph capability flags and separator string.
    pub glyphs: GlyphsInput,
    /// Raw statusline plugin options forwarded from `[statusline]`.
    pub config: Value,
}

impl StatusLineInput {
    /// Builds a [`StatusLineInput`] snapshot from `app` and the live terminal `width`.
    #[must_use]
    pub fn from_app(app: &App, width: u16) -> Self {
        let cwd = app.cwd().map_or_else(
            || {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            },
            str::to_owned,
        );
        let status = match app.status() {
            AppStatus::Idle => "idle".to_owned(),
            AppStatus::Thinking => "thinking".to_owned(),
            AppStatus::Streaming => "streaming".to_owned(),
            AppStatus::RunningTool(name) => format!("tool:{name}"),
        };
        let display_name =
            (!app.model_display_name().is_empty()).then(|| app.model_display_name().to_owned());
        let config = serde_json::to_value(&app.statusline().options).unwrap_or(Value::Null);

        Self {
            cwd,
            model: ModelInput {
                id: app.model().to_owned(),
                display_name,
            },
            context: ContextInput {
                used_tokens: app.latest_context_tokens(),
                window_size: app.context_window(),
            },
            status,
            width,
            expanded: app.expanded(),
            theme: ThemeInput::from_theme(app.theme()),
            glyphs: GlyphsInput::from_glyphs(&app.tui_config().glyphs),
            config,
        }
    }
}

/// Rendered statusline response payload returned by `ox-plugin-statusline` `render` RPC calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineOutput {
    /// ANSI SGR-styled lines to render in the status bar.
    pub lines: Vec<String>,
}

/// Runs a one-shot external statusline command with `input` as JSON on stdin, returning stdout.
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
        .process_group(0)
        .spawn()
        .with_context(|| format!("spawn statusline command `{program}`"))?;
    let mut pg_guard = ProcessGroupGuard::from_raw_pid(child.id());

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(&payload)
        && err.kind() != ErrorKind::BrokenPipe
    {
        return Err(err).with_context(|| format!("write stdin to `{program}`"));
    }

    let output = child
        .wait_with_output()
        .with_context(|| format!("wait for statusline command `{program}`"))?;
    pg_guard.disarm();

    if !output.status.success() {
        bail!(
            "statusline command `{program}` exited with {}",
            output.status
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

/// Computes the vertical row height required for the statusline bar.
///
/// Returns `0` when the statusline is disabled or no rendered lines are cached, collapsing the
/// slot completely. Otherwise returns the cached line count clamped to
/// `1..=MAX_EXTERNAL_STATUSLINE_LINES`.
#[must_use]
pub(crate) fn statusline_height(app: &App) -> u16 {
    if !app.statusline().enabled {
        return 0;
    }
    let cached = app.statusline_lines();
    if cached.is_empty() {
        return 0;
    }
    u16::try_from(cached.len().min(MAX_EXTERNAL_STATUSLINE_LINES)).unwrap_or(1)
}

/// Renders the cached statusline lines for `app` into `area`.
pub fn render_statusline(app: &App, frame: &mut Frame, area: Rect) {
    if area.height == 0 || !app.statusline().enabled {
        return;
    }
    let cached = app.statusline_lines();
    if cached.is_empty() {
        return;
    }
    let count = cached
        .len()
        .min(MAX_EXTERNAL_STATUSLINE_LINES)
        .min(usize::from(area.height));
    for (offset, line) in cached[..count].iter().enumerate() {
        let row_y = area
            .y
            .saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        frame.render_widget(line, Rect::new(area.x, row_y, area.width, 1));
    }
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

/// Parses a slice of pre-split ANSI SGR-styled lines (for example from [`StatusLineOutput::lines`])
/// into Ratatui [`Line`]s, capped at [`MAX_EXTERNAL_STATUSLINE_LINES`].
#[must_use]
pub fn parse_ansi_line_slice(lines: &[String]) -> Vec<Line<'static>> {
    let mut end = lines.len().min(MAX_EXTERNAL_STATUSLINE_LINES);
    while end > 0 && lines[end - 1].is_empty() {
        end -= 1;
    }
    lines[..end]
        .iter()
        .map(|line| parse_single_ansi_line(line))
        .collect()
}

fn split_external_lines(input: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = input.lines().take(MAX_EXTERNAL_STATUSLINE_LINES).collect();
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

fn format_color(color: Color) -> Option<String> {
    let name = match color {
        Color::Rgb(r, g, b) => return Some(format!("#{r:02x}{g:02x}{b:02x}")),
        Color::Black => "black",
        Color::Red => "red",
        Color::Green => "green",
        Color::Yellow => "yellow",
        Color::Blue => "blue",
        Color::Magenta => "magenta",
        Color::Cyan => "cyan",
        Color::Gray => "gray",
        Color::DarkGray => "dark_gray",
        Color::LightRed => "light_red",
        Color::LightGreen => "light_green",
        Color::LightYellow => "light_yellow",
        Color::LightBlue => "light_blue",
        Color::LightMagenta => "light_magenta",
        Color::LightCyan => "light_cyan",
        Color::White => "white",
        Color::Reset => "reset",
        Color::Indexed(_) => return None,
    };
    Some(name.to_owned())
}

const fn modifier_flag(style: Style, modifier: Modifier) -> Option<bool> {
    if style.add_modifier.contains(modifier) {
        Some(true)
    } else if style.sub_modifier.contains(modifier) {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
