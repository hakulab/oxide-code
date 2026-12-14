//! Wire protocol DTOs exchanged between `ox-tui` and TUI plugins (views and statusline).

use serde::{Deserialize, Serialize};
use serde_json::Value;

const DEFAULT_WIDTH: u16 = 80;
const DEFAULT_STATUS_SEPARATOR: &str = " · ";

/// Serializable style slot passed to plugins in render and statusline contexts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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
        if let Some(fg) = self.fg.as_deref().and_then(|c| color_to_sgr(c, false)) {
            codes.push(fg);
        }
        if let Some(bg) = self.bg.as_deref().and_then(|c| color_to_sgr(c, true)) {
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    pub window_size: Option<u64>,
}

/// Semantic theme slots sent to `ox-plugin-statusline` and custom statusline commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Output token throughput (tokens / s) of the latest completed turn, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens_per_sec: Option<f64>,
    /// Current agent status (`idle`, `thinking`, `streaming`, or `tool:<name>`).
    #[serde(default = "default_status")]
    pub status: String,
    /// Number of currently active subagents, omitted when zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_subagents: Option<u32>,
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

/// Rendered statusline output returned by `ox-plugin-statusline` `render` RPC calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

fn color_to_sgr(color: &str, is_bg: bool) -> Option<String> {
    if let Some(hex) = color.strip_prefix('#')
        && hex.len() == 6
        && hex.is_ascii()
    {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        let prefix = if is_bg { 48 } else { 38 };
        return Some(format!("{prefix};2;{r};{g};{b}"));
    }

    let code = match (color, is_bg) {
        ("black", false) => "30",
        ("red", false) => "31",
        ("green", false) => "32",
        ("yellow", false) => "33",
        ("blue", false) => "34",
        ("magenta", false) => "35",
        ("cyan", false) => "36",
        ("gray", false) => "37",
        ("reset", false) => "39",
        ("dark_gray", false) => "90",
        ("light_red", false) => "91",
        ("light_green", false) => "92",
        ("light_yellow", false) => "93",
        ("light_blue", false) => "94",
        ("light_magenta", false) => "95",
        ("light_cyan", false) => "96",
        ("white", false) => "97",
        ("black", true) => "40",
        ("red", true) => "41",
        ("green", true) => "42",
        ("yellow", true) => "43",
        ("blue", true) => "44",
        ("magenta", true) => "45",
        ("cyan", true) => "46",
        ("gray", true) => "47",
        ("reset", true) => "49",
        ("dark_gray", true) => "100",
        ("light_red", true) => "101",
        ("light_green", true) => "102",
        ("light_yellow", true) => "103",
        ("light_blue", true) => "104",
        ("light_magenta", true) => "105",
        ("light_cyan", true) => "106",
        ("white", true) => "107",
        _ => return None,
    };
    Some(code.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_style_to_ansi_sgr_formats_rgb_named_reset_and_modifiers() {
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

        let named = ThemeStyle {
            fg: Some("light_cyan".into()),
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
    fn statusline_input_telemetry_fields_omit_none_and_round_trip_some() {
        let minimal = StatusLineInput {
            cwd: "/work".into(),
            model: ModelInput {
                id: "test-model".into(),
                display_name: None,
            },
            reasoning_effort: None,
            context: ContextInput {
                used_tokens: 100,
                window_size: None,
            },
            cost_usd: None,
            output_tokens_per_sec: None,
            status: "idle".into(),
            active_subagents: None,
            width: 80,
            expanded: false,
            theme: ThemeInput::default(),
            glyphs: GlyphsInput::default(),
            config: Value::Null,
        };
        let minimal_json = serde_json::to_value(&minimal).expect("serialize minimal");
        assert!(minimal_json.get("reasoning_effort").is_none());
        assert!(minimal_json.get("cost_usd").is_none());
        assert!(minimal_json.get("output_tokens_per_sec").is_none());
        assert!(minimal_json.get("active_subagents").is_none());
        let decoded_minimal: StatusLineInput =
            serde_json::from_value(minimal_json).expect("deserialize minimal");
        assert_eq!(decoded_minimal, minimal);

        let enriched = StatusLineInput {
            reasoning_effort: Some("high".into()),
            cost_usd: Some(0.0425),
            output_tokens_per_sec: Some(64.5),
            active_subagents: Some(2),
            ..minimal
        };
        let enriched_json = serde_json::to_value(&enriched).expect("serialize enriched");
        assert_eq!(enriched_json["reasoning_effort"], "high");
        assert_eq!(enriched_json["cost_usd"], 0.0425);
        assert_eq!(enriched_json["output_tokens_per_sec"], 64.5);
        assert_eq!(enriched_json["active_subagents"], 2);
        let decoded_enriched: StatusLineInput =
            serde_json::from_value(enriched_json).expect("deserialize enriched");
        assert_eq!(decoded_enriched, enriched);
    }
}
