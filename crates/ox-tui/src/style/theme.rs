//! Semantic color palette, TOML theme loading, and rendering context for the terminal UI.

use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context as _, Result, anyhow};
use ox_core::config::deep_merge_table;
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};

use crate::style::config::{merge_tui_table, resolve_tui_config};
use crate::style::loader::{InheritedToml, load_inherited_file, load_inherited_toml};

const BUILTIN_THEME_NAMES: &[&str] = &[
    "catppuccin-mocha",
    "catppuccin-latte",
    "material-dark",
    "ansi",
];
const CATPPUCCIN_MOCHA_TOML: &str = include_str!("../../themes/catppuccin-mocha.toml");
const CATPPUCCIN_LATTE_TOML: &str = include_str!("../../themes/catppuccin-latte.toml");
const MATERIAL_DARK_TOML: &str = include_str!("../../themes/material-dark.toml");
const ANSI_TOML: &str = include_str!("../../themes/ansi.toml");

static CATPPUCCIN_MOCHA_TABLE: LazyLock<toml::Table> =
    LazyLock::new(|| parse_builtin_table(CATPPUCCIN_MOCHA_TOML));
static CATPPUCCIN_LATTE_TABLE: LazyLock<toml::Table> =
    LazyLock::new(|| parse_builtin_table(CATPPUCCIN_LATTE_TOML));
static MATERIAL_DARK_TABLE: LazyLock<toml::Table> =
    LazyLock::new(|| parse_builtin_table(MATERIAL_DARK_TOML));
static ANSI_TABLE: LazyLock<toml::Table> = LazyLock::new(|| parse_builtin_table(ANSI_TOML));

static CATPPUCCIN_MOCHA_THEME: LazyLock<Theme> = LazyLock::new(|| {
    Theme::from_merged_table(CATPPUCCIN_MOCHA_TABLE.clone())
        .expect("bundled catppuccin-mocha theme must resolve cleanly")
});
static CATPPUCCIN_LATTE_THEME: LazyLock<Theme> = LazyLock::new(|| {
    Theme::from_merged_table(CATPPUCCIN_LATTE_TABLE.clone())
        .expect("bundled catppuccin-latte theme must resolve cleanly")
});
static MATERIAL_DARK_THEME: LazyLock<Theme> = LazyLock::new(|| {
    Theme::from_merged_table(MATERIAL_DARK_TABLE.clone())
        .expect("bundled material-dark theme must resolve cleanly")
});
static ANSI_THEME: LazyLock<Theme> = LazyLock::new(|| {
    Theme::from_merged_table(ANSI_TABLE.clone()).expect("bundled ansi theme must resolve cleanly")
});

/// Semantic styles used across the TUI transcript, overlays, input box, and status bar.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Theme {
    /// Window chrome, borders, muted labels, and status bar styles.
    #[serde(default)]
    pub chrome: ChromeTheme,
    /// User, thinking, assistant, and system message styles.
    #[serde(default)]
    pub message: MessageTheme,
    /// Tool execution status and body styles.
    #[serde(default)]
    pub tool: ToolTheme,
    /// Markdown block and inline formatting styles.
    #[serde(default)]
    pub markdown: MarkdownTheme,
    /// Syntax highlighting token styles for fenced code blocks.
    #[serde(default)]
    pub code: CodeTheme,
    /// Unified diff added and removed line styles.
    #[serde(default)]
    pub diff: DiffTheme,
    /// Overlay dialog and selection list styles.
    #[serde(default)]
    pub overlay: OverlayTheme,
    /// Optional statusline segment style overrides.
    #[serde(default)]
    pub statusline: StatusLineTheme,
    /// Optional TUI layout, input, and chrome defaults bundled with the theme.
    pub tui: Option<toml::Table>,
}

/// Window chrome, borders, muted labels, and status bar styles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChromeTheme {
    /// Border style for unfocused panes and dividers.
    #[serde(deserialize_with = "deserialize_style")]
    pub border: Style,
    /// Focused border style for active input or overlay panes.
    #[serde(deserialize_with = "deserialize_style")]
    pub border_focused: Style,
    /// Muted placeholder or secondary metadata text.
    #[serde(deserialize_with = "deserialize_style")]
    pub muted: Style,
    /// Status bar background and foreground.
    #[serde(deserialize_with = "deserialize_style")]
    pub status_bar: Style,
}

/// User, thinking, assistant, and system message styles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MessageTheme {
    /// Prefix label for user prompts.
    #[serde(deserialize_with = "deserialize_style")]
    pub user_prefix: Style,
    /// Body text for user prompts.
    #[serde(deserialize_with = "deserialize_style")]
    pub user_body: Style,
    /// Prefix label for model reasoning.
    #[serde(deserialize_with = "deserialize_style")]
    pub thinking_prefix: Style,
    /// Body text for model reasoning.
    #[serde(deserialize_with = "deserialize_style")]
    pub thinking_body: Style,
    /// Prefix label for assistant responses.
    #[serde(deserialize_with = "deserialize_style")]
    pub assistant_prefix: Style,
    /// Body text for assistant responses.
    #[serde(deserialize_with = "deserialize_style")]
    pub assistant_body: Style,
    /// System notice or harness error text.
    #[serde(deserialize_with = "deserialize_style")]
    pub system: Style,
}

/// Tool execution status and body styles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolTheme {
    /// Running tool status label.
    #[serde(deserialize_with = "deserialize_style")]
    pub running: Style,
    /// Successful tool status label.
    #[serde(deserialize_with = "deserialize_style")]
    pub ok: Style,
    /// Failed tool status label.
    #[serde(deserialize_with = "deserialize_style")]
    pub error: Style,
    /// Indented tool arguments and output body.
    #[serde(deserialize_with = "deserialize_style")]
    pub body: Style,
}

/// Markdown block and inline formatting styles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MarkdownTheme {
    /// Markdown heading lines.
    #[serde(deserialize_with = "deserialize_style")]
    pub heading: Style,
    /// Markdown list bullet markers.
    #[serde(deserialize_with = "deserialize_style")]
    pub bullet: Style,
    /// Markdown inline code spans.
    #[serde(deserialize_with = "deserialize_style")]
    pub inline_code: Style,
    /// Markdown links, bare URLs, and issue references.
    #[serde(deserialize_with = "deserialize_style")]
    pub link: Style,
    /// Markdown fenced code block body.
    #[serde(deserialize_with = "deserialize_style")]
    pub code_block: Style,
    /// Markdown fenced code block border and language tag.
    #[serde(deserialize_with = "deserialize_style")]
    pub code_fence: Style,
    /// Markdown blockquote prefix and body.
    #[serde(deserialize_with = "deserialize_style")]
    pub blockquote: Style,
    /// Markdown thematic break horizontal rule.
    #[serde(deserialize_with = "deserialize_style")]
    pub rule: Style,
    /// Markdown table box-drawing borders.
    #[serde(deserialize_with = "deserialize_style")]
    pub table_border: Style,
    /// Markdown table header cells.
    #[serde(deserialize_with = "deserialize_style")]
    pub table_header: Style,
}

/// Syntax highlighting token styles for fenced code blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodeTheme {
    /// Syntax-highlighted keywords in fenced code blocks.
    #[serde(deserialize_with = "deserialize_style")]
    pub keyword: Style,
    /// Syntax-highlighted strings in fenced code blocks.
    #[serde(deserialize_with = "deserialize_style")]
    pub string: Style,
    /// Syntax-highlighted comments in fenced code blocks.
    #[serde(deserialize_with = "deserialize_style")]
    pub comment: Style,
    /// Syntax-highlighted numbers in fenced code blocks.
    #[serde(deserialize_with = "deserialize_style")]
    pub number: Style,
    /// Syntax-highlighted types in fenced code blocks.
    #[serde(rename = "type", deserialize_with = "deserialize_style")]
    pub type_name: Style,
}

/// Unified diff added and removed line styles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiffTheme {
    /// Added diff lines and header `+N` stats.
    #[serde(deserialize_with = "deserialize_style")]
    pub added: Style,
    /// Removed diff lines and header `-M` stats.
    #[serde(deserialize_with = "deserialize_style")]
    pub removed: Style,
}

/// Overlay dialog and selection list styles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OverlayTheme {
    /// Overlay title and prompt text.
    #[serde(deserialize_with = "deserialize_style")]
    pub title: Style,
    /// Highlighted item in an overlay list or confirmation bar.
    #[serde(deserialize_with = "deserialize_style")]
    pub selected: Style,
    /// Unselected item in an overlay list or confirmation bar.
    #[serde(deserialize_with = "deserialize_style")]
    pub item: Style,
}

/// Optional statusline segment style overrides.
///
/// Unspecified slots (`None`) fall back to each statusline layout's built-in theme defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatusLineTheme {
    /// Optional override for the `model` segment.
    #[serde(deserialize_with = "deserialize_optional_style")]
    pub model: Option<Style>,
    /// Optional override for the `expanded` segment.
    #[serde(deserialize_with = "deserialize_optional_style")]
    pub expanded: Option<Style>,
    /// Optional override for `{ command = [...] }` segments.
    #[serde(deserialize_with = "deserialize_optional_style")]
    pub command: Option<Style>,
}

impl Default for Theme {
    fn default() -> Self {
        CATPPUCCIN_MOCHA_THEME.clone()
    }
}

impl Theme {
    /// Returns the optional `[tui]` defaults declared by this theme.
    pub const fn tui_overrides(&self) -> Option<&toml::Table> {
        self.tui.as_ref()
    }

    /// Returns the names of all built-in palettes.
    pub const fn builtin_names() -> &'static [&'static str] {
        BUILTIN_THEME_NAMES
    }

    /// Returns a built-in palette by name, or `None` if unknown.
    pub fn by_name(name: &str) -> Option<Self> {
        let cached = match name.trim().to_ascii_lowercase().as_str() {
            "catppuccin-mocha" => &*CATPPUCCIN_MOCHA_THEME,
            "catppuccin-latte" => &*CATPPUCCIN_LATTE_THEME,
            "material-dark" => &*MATERIAL_DARK_THEME,
            "ansi" => &*ANSI_THEME,
            _ => return None,
        };
        Some(cached.clone())
    }

    /// Parses a TOML theme document, applying optional partial overrides onto a base palette.
    pub fn from_toml(input: &str) -> Result<Self> {
        let merged = load_inherited_toml::<ThemeLoader>(input)?;
        Self::from_merged_table(merged)
    }

    /// Loads a TOML theme file from disk, resolving `inherits` against built-in palettes or
    /// relative / absolute theme file paths with cycle detection.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self> {
        let merged = load_inherited_file::<ThemeLoader>(path.as_ref())?;
        Self::from_merged_table(merged)
    }

    fn from_merged_table(table: toml::Table) -> Result<Self> {
        let theme: Self = toml::Value::Table(table).try_into()?;
        if let Some(tui) = &theme.tui {
            _ = resolve_tui_config(Some(tui), None, &toml::Table::new())
                .context("invalid `[tui]` section in theme")?;
        }
        Ok(theme)
    }
}

struct ThemeLoader;

impl InheritedToml for ThemeLoader {
    const KIND: &'static str = "theme";

    fn load_builtin(name: &str) -> Option<toml::Table> {
        let cached = match name.trim().to_ascii_lowercase().as_str() {
            "catppuccin-mocha" => &*CATPPUCCIN_MOCHA_TABLE,
            "catppuccin-latte" => &*CATPPUCCIN_LATTE_TABLE,
            "material-dark" => &*MATERIAL_DARK_TABLE,
            "ansi" => &*ANSI_TABLE,
            _ => return None,
        };
        Some(cached.clone())
    }

    fn default_base() -> toml::Table {
        CATPPUCCIN_MOCHA_TABLE.clone()
    }

    fn merge(base: &mut toml::Table, mut overlay: toml::Table) {
        if let Some(overlay_tui) = overlay.remove("tui") {
            match (base.get_mut("tui"), overlay_tui) {
                (Some(toml::Value::Table(base_tui)), toml::Value::Table(overlay_tui)) => {
                    merge_tui_table(base_tui, overlay_tui);
                }
                (_, value) => {
                    base.insert("tui".to_owned(), value);
                }
            }
        }
        deep_merge_table(base, overlay);
    }
}

/// Serializable style override for a single semantic theme slot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StyleSpec {
    /// Foreground color (`#RRGGBB` hex or ANSI color name).
    pub fg: Option<String>,
    /// Background color (`#RRGGBB` hex or ANSI color name).
    pub bg: Option<String>,
    /// Bold text modifier.
    pub bold: Option<bool>,
    /// Italic text modifier.
    pub italic: Option<bool>,
    /// Dim text modifier.
    pub dim: Option<bool>,
    /// Underlined text modifier.
    pub underlined: Option<bool>,
}

impl StyleSpec {
    fn into_style(self) -> Result<Style> {
        let mut style = Style::default();
        if let Some(fg) = &self.fg {
            style = style.fg(parse_color(fg)?);
        }
        if let Some(bg) = &self.bg {
            style = style.bg(parse_color(bg)?);
        }
        style = apply_modifier(style, Modifier::BOLD, self.bold);
        style = apply_modifier(style, Modifier::ITALIC, self.italic);
        style = apply_modifier(style, Modifier::DIM, self.dim);
        style = apply_modifier(style, Modifier::UNDERLINED, self.underlined);
        Ok(style)
    }
}

/// Read-only rendering parameters passed down to transcript and widget builders.
#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    /// Available content width in terminal columns.
    pub width: u16,
    /// Active semantic theme.
    pub theme: &'a Theme,
    /// Whether collapsible thinking blocks and tool outputs are expanded.
    pub expanded: bool,
}

fn parse_builtin_table(raw: &str) -> toml::Table {
    toml::from_str(raw).expect("bundled built-in theme TOML must be valid")
}

fn deserialize_style<'de, D>(deserializer: D) -> std::result::Result<Style, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let spec = StyleSpec::deserialize(deserializer)?;
    spec.into_style().map_err(serde::de::Error::custom)
}

fn deserialize_optional_style<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Style>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let spec = Option::<StyleSpec>::deserialize(deserializer)?;
    spec.map(StyleSpec::into_style)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn apply_modifier(style: Style, modifier: Modifier, enabled: Option<bool>) -> Style {
    match enabled {
        Some(true) => style.add_modifier(modifier),
        Some(false) => style.remove_modifier(modifier),
        None => style,
    }
}

fn parse_color(raw: &str) -> Result<Color> {
    ox_tui_ansi::parse_color(raw).ok_or_else(|| {
        if raw.trim().starts_with('#') {
            anyhow!("invalid hex color `{raw}`: expected `#RRGGBB`")
        } else {
            anyhow!("unknown color `{raw}`: expected `#RRGGBB` hex or ANSI color name")
        }
    })
}

#[cfg(test)]
mod tests;
