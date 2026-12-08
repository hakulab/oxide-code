//! Wire protocol types exchanged between `ox-tui` and `ox-plugin-statusline`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::color::{Color, Modifiers, Style, resolve_theme_style};
use crate::config::StatusLineConfig;

const DEFAULT_WIDTH: u16 = 80;
const DEFAULT_STATUS_SEPARATOR: &str = " · ";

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

/// Optional semantic theme slots sent by the host.
///
/// Unspecified base slots default to the Catppuccin Mocha palette. Optional segment override slots
/// (`model`, `expanded`, `command`) default to `None`.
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

/// Resolved concrete styles derived from [`ThemeInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTheme {
    /// Status bar background and foreground.
    pub status_bar: Style,
    /// Muted separator and secondary label style.
    pub muted: Style,
    /// Border style for neutral pill backgrounds.
    pub border: Style,
    /// Focused border accent style.
    pub border_focused: Style,
    /// Selected highlight style.
    pub selected: Style,
    /// Healthy / ok semantic style.
    pub tool_ok: Style,
    /// Active / warning semantic style.
    pub tool_running: Style,
    /// Error / critical semantic style.
    pub tool_error: Style,
    /// Optional theme override for `model`.
    pub model: Option<Style>,
    /// Optional theme override for `expanded`.
    pub expanded: Option<Style>,
    /// Optional theme override for command segments.
    pub command: Option<Style>,
}

impl ThemeInput {
    /// Resolves this wire theme into concrete [`Style`] values, applying Catppuccin Mocha defaults
    /// for omitted base slots.
    pub fn resolve(&self) -> ResolvedTheme {
        let default_status_bar = Style::default()
            .fg(Color::Rgb(0xcd, 0xd6, 0xf4))
            .bg(Color::Rgb(0x31, 0x32, 0x44));
        let default_muted = Style::default().fg(Color::Rgb(0x6c, 0x70, 0x86));
        let default_border = Style::default().fg(Color::Rgb(0x45, 0x47, 0x5a));
        let default_border_focused = Style::default().fg(Color::Rgb(0xb4, 0xbe, 0xfe));
        let default_selected = Style::default()
            .fg(Color::Rgb(0x1e, 0x1e, 0x2e))
            .bg(Color::Rgb(0xb4, 0xbe, 0xfe))
            .add_modifier(Modifiers::BOLD);
        let default_tool_ok = Style::default().fg(Color::Rgb(0x89, 0xb4, 0xfa));
        let default_tool_running = Style::default().fg(Color::Rgb(0xf9, 0xe2, 0xaf));
        let default_tool_error = Style::default().fg(Color::Rgb(0xf3, 0x8b, 0xa8));

        ResolvedTheme {
            status_bar: self
                .status_bar
                .as_ref()
                .map_or(default_status_bar, resolve_theme_style),
            muted: self
                .muted
                .as_ref()
                .map_or(default_muted, resolve_theme_style),
            border: self
                .border
                .as_ref()
                .map_or(default_border, resolve_theme_style),
            border_focused: self
                .border_focused
                .as_ref()
                .map_or(default_border_focused, resolve_theme_style),
            selected: self
                .selected
                .as_ref()
                .map_or(default_selected, resolve_theme_style),
            tool_ok: self
                .tool_ok
                .as_ref()
                .map_or(default_tool_ok, resolve_theme_style),
            tool_running: self
                .tool_running
                .as_ref()
                .map_or(default_tool_running, resolve_theme_style),
            tool_error: self
                .tool_error
                .as_ref()
                .map_or(default_tool_error, resolve_theme_style),
            model: self.model.as_ref().map(resolve_theme_style),
            expanded: self.expanded.as_ref().map(resolve_theme_style),
            command: self.command.as_ref().map(resolve_theme_style),
        }
    }
}

/// Glyph capabilities and separator settings passed in [`StatusLineInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlyphsInput {
    /// Whether ASCII-only fallback glyphs should be used.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ascii: bool,
    /// Whether Nerd Font icons are active.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nerd: bool,
    /// Separator placed between adjacent plain-mode segments.
    #[serde(default = "default_status_separator")]
    pub status_separator: String,
}

impl Default for GlyphsInput {
    fn default() -> Self {
        Self {
            ascii: false,
            nerd: false,
            status_separator: default_status_separator(),
        }
    }
}

/// Request payload for `render` RPC calls and `--once` stdin input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineInput {
    /// Active working directory path used when running command segments.
    #[serde(default)]
    pub cwd: String,
    /// Active model details.
    pub model: ModelInput,
    /// Context usage details.
    pub context: ContextInput,
    /// Current agent status (`idle`, `thinking`, `streaming`, or `tool:<name>`).
    #[serde(default = "default_status")]
    pub status: String,
    /// Available terminal width in display columns.
    #[serde(default = "default_width")]
    pub width: u16,
    /// Whether collapsible tool outputs are currently expanded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expanded: bool,
    /// Semantic theme palette and optional statusline overrides.
    #[serde(default)]
    pub theme: ThemeInput,
    /// Glyph capability flags and separator string.
    #[serde(default)]
    pub glyphs: GlyphsInput,
    /// Raw statusline configuration deserialized into [`StatusLineConfig`].
    #[serde(default)]
    pub config: Value,
}

impl StatusLineInput {
    /// Deserializes [`Self::config`] into [`StatusLineConfig`], defaulting when `null`.
    pub fn parse_config(&self) -> Result<StatusLineConfig, serde_json::Error> {
        if self.config.is_null() {
            return Ok(StatusLineConfig::default());
        }
        serde_json::from_value(self.config.clone())
    }

    /// Returns the display label for the active model (`display_name` when non-empty, else `id`).
    pub fn model_display(&self) -> &str {
        self.model
            .display_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.model.id)
    }
}

/// Rendered statusline output returned by `render` RPC calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineOutput {
    /// ANSI SGR-styled lines to render in the status bar.
    pub lines: Vec<String>,
}

fn default_status() -> String {
    "idle".to_owned()
}

const fn default_width() -> u16 {
    DEFAULT_WIDTH
}

fn default_status_separator() -> String {
    DEFAULT_STATUS_SEPARATOR.to_owned()
}
