//! Wire protocol DTOs exchanged between `ox-tui` and TUI plugins (views and statusline).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::plugin::SessionMode;

const DEFAULT_WIDTH: u16 = 80;
const DEFAULT_STATUS_SEPARATOR: &str = " · ";

/// Maximum number of clickable hit regions accepted per rendered plugin surface.
pub const MAX_HIT_REGIONS: usize = 64;

/// Canonical terminal color parsed from a wire color string (`#RRGGBB`, ANSI color name,
/// `"reset"`, or 256-color palette index `"0"`..`"255"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WireColor {
    /// Reset foreground or background to the terminal default (`"reset"`).
    Reset,
    /// ANSI color 0 (SGR 30 / 40).
    Black,
    /// ANSI color 1 (SGR 31 / 41).
    Red,
    /// ANSI color 2 (SGR 32 / 42).
    Green,
    /// ANSI color 3 (SGR 33 / 43).
    Yellow,
    /// ANSI color 4 (SGR 34 / 44).
    Blue,
    /// ANSI color 5 (SGR 35 / 45).
    Magenta,
    /// ANSI color 6 (SGR 36 / 46).
    Cyan,
    /// ANSI color 7 (SGR 37 / 47, serialized as `"gray"`).
    Gray,
    /// ANSI color 8 (SGR 90 / 100, serialized as `"dark_gray"`).
    DarkGray,
    /// ANSI color 9 (SGR 91 / 101, serialized as `"light_red"`).
    LightRed,
    /// ANSI color 10 (SGR 92 / 102, serialized as `"light_green"`).
    LightGreen,
    /// ANSI color 11 (SGR 93 / 103, serialized as `"light_yellow"`).
    LightYellow,
    /// ANSI color 12 (SGR 94 / 104, serialized as `"light_blue"`).
    LightBlue,
    /// ANSI color 13 (SGR 95 / 105, serialized as `"light_magenta"`).
    LightMagenta,
    /// ANSI color 14 (SGR 96 / 106, serialized as `"light_cyan"`).
    LightCyan,
    /// ANSI color 15 (SGR 97 / 107, serialized as `"white"`).
    White,
    /// 256-color palette index (`0..=255`).
    Indexed(u8),
    /// 24-bit true-color RGB triple (`#RRGGBB`).
    Rgb(u8, u8, u8),
}

impl WireColor {
    /// Formats this color as an ANSI SGR parameter sequence without `\x1b[` or `m`.
    #[must_use]
    pub fn to_sgr(self, is_bg: bool) -> String {
        let base: u8 = match self {
            Self::Rgb(r, g, b) => {
                let prefix = if is_bg { 48 } else { 38 };
                return format!("{prefix};2;{r};{g};{b}");
            }
            Self::Indexed(idx) => {
                let prefix = if is_bg { 48 } else { 38 };
                return format!("{prefix};5;{idx}");
            }
            Self::Black => 30,
            Self::Red => 31,
            Self::Green => 32,
            Self::Yellow => 33,
            Self::Blue => 34,
            Self::Magenta => 35,
            Self::Cyan => 36,
            Self::Gray => 37,
            Self::Reset => 39,
            Self::DarkGray => 90,
            Self::LightRed => 91,
            Self::LightGreen => 92,
            Self::LightYellow => 93,
            Self::LightBlue => 94,
            Self::LightMagenta => 95,
            Self::LightCyan => 96,
            Self::White => 97,
        };
        let code = base + if is_bg { 10 } else { 0 };
        code.to_string()
    }
}

/// Parses a wire color string into a [`WireColor`].
///
/// Accepts `#RRGGBB` hex colors, named ANSI colors (including `light_*`, `bright_*`, and
/// hyphenated aliases), `"reset"`, and 256-color palette indices (`"0"`..`"255"`), trimming
/// surrounding whitespace.
#[must_use]
pub fn parse_wire_color(raw: &str) -> Option<WireColor> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(WireColor::Rgb(r, g, b));
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<u8>().ok().map(WireColor::Indexed);
    }

    let color = match trimmed.to_ascii_lowercase().as_str() {
        "reset" => WireColor::Reset,
        "black" => WireColor::Black,
        "red" => WireColor::Red,
        "green" => WireColor::Green,
        "yellow" => WireColor::Yellow,
        "blue" => WireColor::Blue,
        "magenta" => WireColor::Magenta,
        "cyan" => WireColor::Cyan,
        "gray" | "grey" => WireColor::Gray,
        "dark_gray" | "dark-gray" | "darkgray" | "dark_grey" | "dark-grey" | "darkgrey"
        | "bright_black" | "bright-black" => WireColor::DarkGray,
        "light_red" | "light-red" | "bright_red" | "bright-red" => WireColor::LightRed,
        "light_green" | "light-green" | "bright_green" | "bright-green" => WireColor::LightGreen,
        "light_yellow" | "light-yellow" | "bright_yellow" | "bright-yellow" => {
            WireColor::LightYellow
        }
        "light_blue" | "light-blue" | "bright_blue" | "bright-blue" => WireColor::LightBlue,
        "light_magenta" | "light-magenta" | "bright_magenta" | "bright-magenta" => {
            WireColor::LightMagenta
        }
        "light_cyan" | "light-cyan" | "bright_cyan" | "bright-cyan" => WireColor::LightCyan,
        "white" | "bright_white" | "bright-white" => WireColor::White,
        _ => return None,
    };
    Some(color)
}

/// Serializable style slot passed to plugins in render and statusline contexts.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ThemeStyle {
    /// Foreground color (`#RRGGBB` hex, ANSI color name, `"reset"`, or `"0"`..`"255"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    /// Background color (`#RRGGBB` hex, ANSI color name, `"reset"`, or `"0"`..`"255"`).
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
    /// Renders this style as an ANSI SGR escape sequence prefix (or empty string when default).
    pub fn to_ansi_sgr(&self) -> String {
        let mut codes: Vec<String> = Vec::new();
        if self.bold == Some(true) {
            codes.push("1".to_owned());
        }
        if self.dim == Some(true) {
            codes.push("2".to_owned());
        }
        if self.italic == Some(true) {
            codes.push("3".to_owned());
        }
        if self.underlined == Some(true) {
            codes.push("4".to_owned());
        }
        if let Some(fg) = self
            .fg
            .as_deref()
            .and_then(parse_wire_color)
            .map(|color| color.to_sgr(false))
        {
            codes.push(fg);
        }
        if let Some(bg) = self
            .bg
            .as_deref()
            .and_then(parse_wire_color)
            .map(|color| color.to_sgr(true))
        {
            codes.push(bg);
        }
        if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        }
    }
}

/// Glyph capabilities and separator settings passed to plugins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Semantic theme slots serialized to plugins inside [`RenderContextInput`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginThemeInput {
    /// Primary body foreground style.
    #[serde(default)]
    pub fg: ThemeStyle,
    /// Muted / secondary metadata style.
    #[serde(default)]
    pub muted: ThemeStyle,
    /// Neutral border and divider style.
    #[serde(default)]
    pub border: ThemeStyle,
    /// Focused border / subtle accent style.
    #[serde(default)]
    pub border_focused: ThemeStyle,
    /// Highlighted / active selection style.
    #[serde(default)]
    pub selected: ThemeStyle,
    /// View title and prominent KPI value style.
    #[serde(default)]
    pub title: ThemeStyle,
    /// Section heading style.
    #[serde(default)]
    pub heading: ThemeStyle,
    /// Accent / highlight bar style.
    #[serde(default)]
    pub accent: ThemeStyle,
    /// Link / secondary accent style.
    #[serde(default)]
    pub link: ThemeStyle,
    /// Table header row style.
    #[serde(default)]
    pub table_header: ThemeStyle,
    /// Table horizontal rule border style.
    #[serde(default)]
    pub table_border: ThemeStyle,
    /// Healthy / success semantic style.
    #[serde(default)]
    pub ok: ThemeStyle,
    /// Caution / warning semantic style.
    #[serde(default)]
    pub warn: ThemeStyle,
    /// Error / critical semantic style.
    #[serde(default)]
    pub error: ThemeStyle,
    /// Informational notice semantic style.
    #[serde(default)]
    pub info: ThemeStyle,
}

/// Pre-rendered ANSI SGR prefixes corresponding to [`PluginThemeInput`] slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct AnsiPalette {
    /// Reset SGR sequence (`\x1b[0m`).
    pub reset: String,
    /// Bold SGR sequence (`\x1b[1m`).
    pub bold: String,
    /// Dim SGR sequence (`\x1b[2m`).
    pub dim: String,
    /// Primary body foreground SGR prefix.
    pub fg: String,
    /// Muted / secondary metadata SGR prefix.
    pub muted: String,
    /// Neutral border SGR prefix.
    pub border: String,
    /// Focused border SGR prefix.
    pub border_focused: String,
    /// Highlighted / active selection SGR prefix.
    pub selected: String,
    /// View title SGR prefix.
    pub title: String,
    /// Section heading SGR prefix.
    pub heading: String,
    /// Accent / highlight bar SGR prefix.
    pub accent: String,
    /// Link / secondary accent SGR prefix.
    pub link: String,
    /// Table header row SGR prefix.
    pub table_header: String,
    /// Table border SGR prefix.
    pub table_border: String,
    /// Healthy / success SGR prefix.
    pub ok: String,
    /// Caution / warning SGR prefix.
    pub warn: String,
    /// Error / critical SGR prefix.
    pub error: String,
    /// Informational notice SGR prefix.
    pub info: String,
}

impl AnsiPalette {
    /// Builds an [`AnsiPalette`] from a [`PluginThemeInput`].
    pub fn from_theme_input(theme: &PluginThemeInput) -> Self {
        Self {
            reset: "\x1b[0m".to_owned(),
            bold: "\x1b[1m".to_owned(),
            dim: "\x1b[2m".to_owned(),
            fg: theme.fg.to_ansi_sgr(),
            muted: theme.muted.to_ansi_sgr(),
            border: theme.border.to_ansi_sgr(),
            border_focused: theme.border_focused.to_ansi_sgr(),
            selected: theme.selected.to_ansi_sgr(),
            title: theme.title.to_ansi_sgr(),
            heading: theme.heading.to_ansi_sgr(),
            accent: theme.accent.to_ansi_sgr(),
            link: theme.link.to_ansi_sgr(),
            table_header: theme.table_header.to_ansi_sgr(),
            table_border: theme.table_border.to_ansi_sgr(),
            ok: theme.ok.to_ansi_sgr(),
            warn: theme.warn.to_ansi_sgr(),
            error: theme.error.to_ansi_sgr(),
            info: theme.info.to_ansi_sgr(),
        }
    }
}

/// Frontend render context forwarded in `PluginCommandContext::render`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct RenderContextInput {
    /// Available body width in display columns (excluding shell horizontal padding).
    pub width: u16,
    /// Available body height in display rows (excluding shell header, dividers, and footer).
    pub height: u16,
    /// Glyph capabilities and separator string.
    pub glyphs: GlyphsInput,
    /// Semantic theme palette.
    pub theme: PluginThemeInput,
    /// Pre-rendered ANSI SGR prefixes for zero-dependency script plugins.
    pub ansi: AnsiPalette,
}

/// Interactive filter preset shown in a plugin view header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ViewFilter {
    /// Stable filter identifier.
    pub id: String,
    /// Short display label for the filter.
    pub label: String,
    /// Raw command argument string passed to `command/invoke` when selected.
    #[serde(default)]
    pub args: String,
}

/// Single pre-rendered tab inside a [`PluginViewPayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ViewTab {
    /// Optional stable tab identifier (defaults to `tab-<idx>` on the host when omitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Short display label for the tab.
    pub label: String,
    /// Optional secondary scope label (for example `"Last 7 days"` or `"Current session"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    /// Whether top-level view filters apply to this tab.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filterable: bool,
    /// ANSI SGR-encoded lines rendered for the host viewport.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
    /// Optional clickable regions in 0-based tab-local cell coordinates.
    #[serde(
        default,
        deserialize_with = "crate::serde_util::deserialize_tolerant_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub regions: Vec<SurfaceHitRegion>,
}

/// Wire payload for a fullscreen plugin view returned in `PluginCommandOutput::view`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginViewPayload {
    /// Human-readable view title.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Optional secondary subtitle displayed alongside the title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    /// Optional filter presets that re-invoke the command with [`ViewFilter::args`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<ViewFilter>,
    /// Identifier of the currently active filter, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_filter: Option<String>,
    /// Optional custom footer note displayed in the footer chrome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
    /// Ordered ANSI-rendered tabs (multi-tab form).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tabs: Option<Vec<ViewTab>>,
    /// Raw ANSI-rendered lines (minimal single-tab shorthand).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
    /// Optional clickable regions for the single-tab shorthand in 0-based body-local cell
    /// coordinates.
    #[serde(
        default,
        deserialize_with = "crate::serde_util::deserialize_tolerant_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub regions: Vec<SurfaceHitRegion>,
}

/// Model metadata passed in [`StatusLineInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ModelInput {
    /// Active wire model identifier.
    pub id: String,
    /// Human-friendly model display name, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// Context window usage passed in [`StatusLineInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct ContextInput {
    /// Latest-turn context tokens used.
    pub used_tokens: u64,
    /// Maximum context window size in tokens, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_size: Option<u64>,
}

/// Semantic theme slots sent to `ox-plugin-statusline` and custom statusline commands.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
    /// Highlighted selection style used for the primary model segment in pill and powerline styles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<ThemeStyle>,
    /// Healthy / ok semantic color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_ok: Option<ThemeStyle>,
    /// Positive / clean semantic color (for example clean Git status).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success: Option<ThemeStyle>,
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

/// Transcript verbosity mode controlling tool-call and thinking visibility.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TranscriptViewMode {
    /// Collapse completed tool calls and thinking blocks into summary rows.
    Focus,
    /// Default compact preview for tool calls and thinking blocks.
    #[default]
    Normal,
    /// Expand all tool calls and thinking blocks.
    Expanded,
}

/// Keybinding labels for toggling transcript verbosity modes, shown in Normal view.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct TranscriptViewHintsInput {
    /// Compact keybinding label for toggling expanded transcript view (for example `"Ctrl+O"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expand: Option<String>,
    /// Compact keybinding label for toggling focus transcript view (for example `"Alt+O"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

impl TranscriptViewHintsInput {
    /// Returns `true` when neither hint label is present.
    pub const fn is_empty(&self) -> bool {
        self.expand.is_none() && self.focus.is_none()
    }
}

/// JSON payload sent to `ox-plugin-statusline` `render` calls and `statusline.command` stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusLineInput {
    /// Active working directory path.
    #[serde(default)]
    pub cwd: String,
    /// Active model details.
    pub model: ModelInput,
    /// Active reasoning effort level (lowercase string), when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Context usage details.
    pub context: ContextInput,
    /// Cumulative estimated session cost in USD, when model pricing is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Cumulative estimated spend for the current local calendar day in USD, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub today_cost_usd: Option<f64>,
    /// Output token throughput (tokens / s) of the latest completed turn, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens_per_sec: Option<f64>,
    /// Current agent status (`idle`, `thinking`, `streaming`, or `tool:<name>`).
    #[serde(default = "default_status")]
    pub status: String,
    /// Active session execution mode, omitted when suppressed (for example during startup).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<SessionMode>,
    /// Number of currently active background tasks, omitted when zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_tasks: Option<u32>,
    /// Available terminal width in display columns.
    #[serde(default = "default_width")]
    pub width: u16,
    /// Whether collapsible tool outputs are currently expanded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expanded: bool,
    /// Active transcript verbosity mode, omitted when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_view: Option<TranscriptViewMode>,
    /// Keybinding labels for toggling transcript verbosity modes, omitted when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_hints: Option<TranscriptViewHintsInput>,
    /// Semantic theme palette and optional statusline overrides.
    #[serde(default)]
    pub theme: ThemeInput,
    /// Glyph capability flags and separator string.
    #[serde(default)]
    pub glyphs: GlyphsInput,
    /// Raw statusline plugin options forwarded from `[statusline]`.
    #[serde(default)]
    pub config: Value,
}

impl StatusLineInput {
    /// Returns the display label for the active model (`display_name` when non-empty, else `id`).
    pub fn model_display(&self) -> &str {
        self.model
            .display_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.model.id)
    }
}

/// Action triggered when clicking a [`SurfaceHitRegion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HitRegionAction {
    /// Invoke a slash command (for example `"/context"`).
    SlashCommand {
        /// Slash command string to invoke.
        command: String,
    },
    /// Re-invoke the owning plugin command with new arguments.
    Reinvoke {
        /// Raw command argument string passed to `command/invoke`.
        args: String,
    },
    /// Display a lightweight local inspection notice without an RPC round-trip.
    Inspect {
        /// Optional short title prefix for the inspection notice.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Single-line inspection detail content.
        content: String,
    },
}

/// Clickable region within a plugin-rendered surface, in 0-based surface-local cell coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct SurfaceHitRegion {
    /// 0-based row offset within the rendered surface.
    pub row: u16,
    /// 0-based display column offset within the rendered surface.
    pub col: u16,
    /// Width in display columns.
    pub width: u16,
    /// Height in rows (defaults to `1`).
    #[serde(default = "default_region_height")]
    pub height: u16,
    /// Action triggered when the region is clicked.
    pub action: HitRegionAction,
}

/// Rendered statusline output returned by `ox-plugin-statusline` `render` RPC calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct StatusLineOutput {
    /// ANSI SGR-styled lines to render in the status bar.
    pub lines: Vec<String>,
    /// Optional clickable regions in 0-based statusline-local cell coordinates.
    #[serde(
        default,
        deserialize_with = "crate::serde_util::deserialize_tolerant_vec",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub regions: Vec<SurfaceHitRegion>,
}

fn default_status_separator() -> String {
    DEFAULT_STATUS_SEPARATOR.to_owned()
}

fn default_status() -> String {
    "idle".to_owned()
}

const fn default_width() -> u16 {
    DEFAULT_WIDTH
}

const fn default_region_height() -> u16 {
    1
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        HitRegionAction, PluginViewPayload, StatusLineOutput, SurfaceHitRegion, ThemeStyle,
        ViewTab, WireColor, parse_wire_color,
    };

    #[test]
    fn parse_wire_color_handles_hex_named_reset_indexed_and_invalid() {
        let cases = [
            ("#89b4fa", Some(WireColor::Rgb(137, 180, 250))),
            ("  #1E1E2E ", Some(WireColor::Rgb(30, 30, 46))),
            ("black", Some(WireColor::Black)),
            ("gray", Some(WireColor::Gray)),
            ("grey", Some(WireColor::Gray)),
            ("dark_gray", Some(WireColor::DarkGray)),
            ("dark-gray", Some(WireColor::DarkGray)),
            ("bright_black", Some(WireColor::DarkGray)),
            ("light_cyan", Some(WireColor::LightCyan)),
            ("bright_cyan", Some(WireColor::LightCyan)),
            ("white", Some(WireColor::White)),
            ("bright_white", Some(WireColor::White)),
            ("reset", Some(WireColor::Reset)),
            ("0", Some(WireColor::Indexed(0))),
            ("208", Some(WireColor::Indexed(208))),
            ("255", Some(WireColor::Indexed(255))),
            ("256", None),
            ("+5", None),
            ("-1", None),
            ("", None),
            ("   ", None),
            ("#12345", None),
            ("#+a+b+c", None),
            ("#a\u{00e9}a\u{00e9}", None),
            ("chartreuse", None),
        ];

        for (raw, expected) in cases {
            assert_eq!(parse_wire_color(raw), expected, "raw `{raw}`");
        }
    }

    #[test]
    fn theme_style_to_ansi_sgr_formats_rgb_indexed_named_reset_and_modifiers() {
        let rgb_bold = ThemeStyle {
            fg: Some("#89b4fa".into()),
            bg: Some("#1e1e2e".into()),
            bold: Some(true),
            italic: Some(true),
            ..ThemeStyle::default()
        };
        assert_eq!(
            rgb_bold.to_ansi_sgr(),
            "\x1b[1;3;38;2;137;180;250;48;2;30;30;46m"
        );

        let indexed = ThemeStyle {
            fg: Some("208".into()),
            bg: Some("235".into()),
            ..ThemeStyle::default()
        };
        assert_eq!(indexed.to_ansi_sgr(), "\x1b[38;5;208;48;5;235m");

        let named = ThemeStyle {
            fg: Some("bright_cyan".into()),
            bg: Some("reset".into()),
            dim: Some(true),
            underlined: Some(true),
            ..ThemeStyle::default()
        };
        assert_eq!(named.to_ansi_sgr(), "\x1b[2;4;96;49m");

        assert_eq!(ThemeStyle::default().to_ansi_sgr(), "");

        let non_ascii_hex = ThemeStyle {
            fg: Some("#a\u{00e9}a\u{00e9}".into()),
            ..ThemeStyle::default()
        };
        assert_eq!(non_ascii_hex.to_ansi_sgr(), "");
    }

    #[test]
    fn statusline_output_and_hit_regions_serialize_and_default_cleanly() {
        let legacy: StatusLineOutput = serde_json::from_value(json!({ "lines": ["ok"] }))
            .expect("deserialize without regions");
        assert_eq!(
            legacy,
            StatusLineOutput {
                lines: vec!["ok".to_owned()],
                regions: Vec::new(),
            }
        );
        let serialized_legacy = serde_json::to_value(&legacy).expect("serialize without regions");
        assert_eq!(serialized_legacy, json!({ "lines": ["ok"] }));

        let parsed: StatusLineOutput = serde_json::from_value(json!({
            "lines": ["model 21%"],
            "regions": [
                {
                    "row": 0,
                    "col": 6,
                    "width": 3,
                    "action": { "type": "slash_command", "command": "/context" }
                }
            ]
        }))
        .expect("deserialize with region defaulting height");
        assert_eq!(
            parsed.regions,
            vec![SurfaceHitRegion {
                row: 0,
                col: 6,
                width: 3,
                height: 1,
                action: HitRegionAction::SlashCommand {
                    command: "/context".to_owned(),
                },
            }]
        );
        let roundtrip: StatusLineOutput =
            serde_json::from_value(serde_json::to_value(&parsed).expect("serialize with regions"))
                .expect("roundtrip");
        assert_eq!(roundtrip, parsed);

        let tolerant: StatusLineOutput = serde_json::from_value(json!({
            "lines": ["model 21%"],
            "regions": [
                {
                    "row": 0,
                    "col": 0,
                    "width": 5,
                    "action": { "type": "future_popover", "id": "details" }
                },
                {
                    "row": 0,
                    "col": 6,
                    "width": 3,
                    "action": { "type": "slash_command", "command": "/context" }
                }
            ]
        }))
        .expect("unknown HitRegionAction variants should be skipped");
        assert_eq!(tolerant.regions, parsed.regions);
        assert!(
            serde_json::from_value::<StatusLineOutput>(json!({
                "lines": ["ok"],
                "regions": "not-an-array"
            }))
            .is_err()
        );
    }

    #[test]
    fn plugin_view_omitted_regions_default_and_omit_on_serialize() {
        let legacy_short: PluginViewPayload = serde_json::from_value(json!({
            "title": "Legacy",
            "lines": ["row 0"]
        }))
        .expect("deserialize single-tab payload without regions");
        assert_eq!(legacy_short.regions, Vec::new());
        assert_eq!(
            serde_json::to_value(&legacy_short).expect("serialize legacy single-tab"),
            json!({
                "title": "Legacy",
                "lines": ["row 0"]
            })
        );

        let legacy_tab: ViewTab = serde_json::from_value(json!({
            "label": "Overview",
            "lines": ["row 0"]
        }))
        .expect("deserialize tab without regions");
        assert_eq!(legacy_tab.regions, Vec::new());
        assert_eq!(
            serde_json::to_value(&legacy_tab).expect("serialize legacy tab"),
            json!({
                "label": "Overview",
                "lines": ["row 0"]
            })
        );
    }

    #[test]
    fn plugin_view_hit_regions_roundtrip_and_tolerate_unknown_actions() {
        let with_regions: PluginViewPayload = serde_json::from_value(json!({
            "title": "Stats",
            "tabs": [
                {
                    "id": "overview",
                    "label": "Overview",
                    "lines": ["header", "day cell"],
                    "regions": [
                        {
                            "row": 0,
                            "col": 0,
                            "width": 6,
                            "action": { "type": "reinvoke", "args": "30d --sort cost" }
                        },
                        {
                            "row": 1,
                            "col": 4,
                            "width": 1,
                            "action": {
                                "type": "inspect",
                                "title": "2026-04-15",
                                "content": "12.4k tokens · $0.42"
                            }
                        },
                        {
                            "row": 1,
                            "col": 6,
                            "width": 2,
                            "action": {
                                "type": "inspect",
                                "content": "No title detail"
                            }
                        },
                        {
                            "row": 0,
                            "col": 10,
                            "width": 4,
                            "action": { "type": "future_action", "foo": "bar" }
                        }
                    ]
                }
            ]
        }))
        .expect("deserialize view with regions and unknown action");

        let tab_regions = &with_regions.tabs.as_ref().expect("tabs")[0].regions;
        assert_eq!(
            tab_regions,
            &vec![
                SurfaceHitRegion {
                    row: 0,
                    col: 0,
                    width: 6,
                    height: 1,
                    action: HitRegionAction::Reinvoke {
                        args: "30d --sort cost".to_owned(),
                    },
                },
                SurfaceHitRegion {
                    row: 1,
                    col: 4,
                    width: 1,
                    height: 1,
                    action: HitRegionAction::Inspect {
                        title: Some("2026-04-15".to_owned()),
                        content: "12.4k tokens · $0.42".to_owned(),
                    },
                },
                SurfaceHitRegion {
                    row: 1,
                    col: 6,
                    width: 2,
                    height: 1,
                    action: HitRegionAction::Inspect {
                        title: None,
                        content: "No title detail".to_owned(),
                    },
                },
            ]
        );

        let serialized = serde_json::to_value(&with_regions).expect("serialize view with regions");
        assert!(
            serialized["tabs"][0]["regions"][2]["action"]
                .get("title")
                .is_none()
        );
        let roundtrip: PluginViewPayload =
            serde_json::from_value(serialized).expect("roundtrip view with regions");
        assert_eq!(roundtrip, with_regions);
    }

    #[test]
    fn plugin_view_single_tab_shorthand_regions_tolerate_unknown_actions() {
        let short_with_regions: PluginViewPayload = serde_json::from_value(json!({
            "lines": ["click me"],
            "regions": [
                {
                    "row": 0,
                    "col": 0,
                    "width": 8,
                    "action": { "type": "slash_command", "command": "/context" }
                },
                {
                    "row": 0,
                    "col": 0,
                    "width": 1,
                    "action": { "type": "unknown_future_variant" }
                }
            ]
        }))
        .expect("deserialize single-tab shorthand with regions");
        assert_eq!(
            short_with_regions.regions,
            vec![SurfaceHitRegion {
                row: 0,
                col: 0,
                width: 8,
                height: 1,
                action: HitRegionAction::SlashCommand {
                    command: "/context".to_owned(),
                },
            }]
        );
    }
}
