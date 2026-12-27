//! Semantic color palette, TOML theme loading, and rendering context for the terminal UI.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context as _, Result, anyhow};
use ox_core::config::deep_merge_table;
use ox_sys::xdg;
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

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Theme {
    #[serde(default)]
    pub chrome: ChromeTheme,
    #[serde(default)]
    pub message: MessageTheme,
    #[serde(default)]
    pub tool: ToolTheme,
    #[serde(default)]
    pub markdown: MarkdownTheme,
    #[serde(default)]
    pub code: CodeTheme,
    #[serde(default)]
    pub diff: DiffTheme,
    #[serde(default)]
    pub overlay: OverlayTheme,
    #[serde(default)]
    pub statusline: StatusLineTheme,
    pub tui: Option<toml::Table>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChromeTheme {
    #[serde(deserialize_with = "deserialize_style")]
    pub border: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub border_focused: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub muted: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub status_bar: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub accent: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MessageTheme {
    #[serde(deserialize_with = "deserialize_style")]
    pub user_prefix: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub user_body: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub thinking_prefix: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub thinking_body: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub assistant_prefix: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub assistant_body: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub system: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolTheme {
    #[serde(deserialize_with = "deserialize_style")]
    pub running: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub ok: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub error: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub body: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MarkdownTheme {
    #[serde(deserialize_with = "deserialize_style")]
    pub heading: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub bullet: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub inline_code: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub link: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub code_block: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub code_fence: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub blockquote: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub rule: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub table_border: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub table_header: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodeTheme {
    #[serde(deserialize_with = "deserialize_style")]
    pub keyword: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub string: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub comment: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub number: Style,
    #[serde(rename = "type", deserialize_with = "deserialize_style")]
    pub type_name: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiffTheme {
    #[serde(deserialize_with = "deserialize_style")]
    pub added: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub removed: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OverlayTheme {
    #[serde(deserialize_with = "deserialize_style")]
    pub title: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub selected: Style,
    #[serde(deserialize_with = "deserialize_style")]
    pub item: Style,
}

/// `None` fields fall back to each statusline layout's built-in theme defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatusLineTheme {
    #[serde(deserialize_with = "deserialize_optional_style")]
    pub model: Option<Style>,
    #[serde(deserialize_with = "deserialize_optional_style")]
    pub expanded: Option<Style>,
    #[serde(deserialize_with = "deserialize_optional_style")]
    pub command: Option<Style>,
}

impl Default for Theme {
    fn default() -> Self {
        CATPPUCCIN_MOCHA_THEME.clone()
    }
}

impl Theme {
    pub const fn tui_overrides(&self) -> Option<&toml::Table> {
        self.tui.as_ref()
    }

    #[must_use]
    pub fn attachment_chip_style(&self) -> Style {
        let mut style = self.message.user_prefix;
        if let Some(bg) = self.markdown.inline_code.bg {
            style = style.bg(bg);
        }
        style
    }

    #[must_use]
    pub fn chrome_accent_style(&self) -> Style {
        if self.chrome.accent == Style::default() {
            self.overlay.title
        } else {
            self.chrome.accent
        }
    }

    pub const fn builtin_names() -> &'static [&'static str] {
        BUILTIN_THEME_NAMES
    }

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

    pub fn from_toml(input: &str) -> Result<Self> {
        let merged = load_inherited_toml::<ThemeLoader>(input)?;
        Self::from_merged_table(merged)
    }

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

/// Color fields accept `#RRGGBB` hex or ANSI color names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StyleSpec {
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: Option<bool>,
    pub dim: Option<bool>,
    pub italic: Option<bool>,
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
        style = apply_modifier(style, Modifier::DIM, self.dim);
        style = apply_modifier(style, Modifier::ITALIC, self.italic);
        style = apply_modifier(style, Modifier::UNDERLINED, self.underlined);
        Ok(style)
    }
}

/// Source of a discoverable TUI theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeSource {
    BuiltIn,
    Custom(PathBuf),
}

/// A built-in or user-installed theme discovered for `/theme`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeEntry {
    pub name: String,
    pub source: ThemeSource,
}

impl ThemeEntry {
    /// Loads the theme definition from the built-in registry or TOML file.
    pub fn load(&self) -> Result<Theme> {
        match &self.source {
            ThemeSource::BuiltIn => Theme::by_name(&self.name)
                .ok_or_else(|| anyhow!("unknown built-in theme `{}`", self.name)),
            ThemeSource::Custom(path) => Theme::load_file(path)
                .with_context(|| format!("failed to load theme `{}`", path.display())),
        }
    }

    #[must_use]
    pub const fn is_custom(&self) -> bool {
        matches!(self.source, ThemeSource::Custom(_))
    }

    /// Returns the `theme = "..."` value that round-trips through `config.toml`.
    ///
    /// Uses the full file path when a custom theme shadows a built-in name or lives outside the
    /// active configuration root's `themes/` directory.
    #[must_use]
    pub fn config_value(&self, themes_dir_is_config_local: bool) -> String {
        match &self.source {
            ThemeSource::BuiltIn => self.name.clone(),
            ThemeSource::Custom(path) => {
                if !themes_dir_is_config_local || Theme::by_name(&self.name).is_some() {
                    path.display().to_string()
                } else {
                    self.name.clone()
                }
            }
        }
    }
}

/// Returns the default user themes directory under `$XDG_CONFIG_HOME/ox/themes` or
/// `~/.config/ox/themes`.
#[must_use]
pub fn default_themes_dir() -> Option<PathBuf> {
    xdg::config_home().map(|dir| dir.join("ox").join("themes"))
}

/// Discovers built-in themes followed by custom `*.toml` themes in `themes_dir`, sorted by name.
#[must_use]
pub fn discover_themes(themes_dir: Option<&Path>) -> Vec<ThemeEntry> {
    let mut entries: Vec<ThemeEntry> = Theme::builtin_names()
        .iter()
        .map(|&name| ThemeEntry {
            name: name.to_owned(),
            source: ThemeSource::BuiltIn,
        })
        .collect();

    let Some(dir) = themes_dir else {
        return entries;
    };
    let Ok(read_dir) = fs::read_dir(dir) else {
        return entries;
    };

    let mut custom: Vec<ThemeEntry> = read_dir
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.trim();
            if stem.is_empty() {
                return None;
            }
            Some(ThemeEntry {
                name: stem.to_owned(),
                source: ThemeSource::Custom(path),
            })
        })
        .collect();
    custom.sort_by(|a, b| a.name.cmp(&b.name));
    entries.extend(custom);
    entries
}

/// Resolves a `/theme <spec>` argument against built-in names, `themes_dir/<spec>.toml`, or a
/// direct file path, returning `(display_name, theme, config_value)`.
pub fn resolve_theme_spec(
    spec: &str,
    themes_dir: Option<&Path>,
    themes_dir_is_config_local: bool,
) -> Result<(String, Theme, String)> {
    let trimmed = spec.trim();
    if let Some(theme) = Theme::by_name(trimmed) {
        let canonical = trimmed.to_ascii_lowercase();
        return Ok((canonical.clone(), theme, canonical));
    }

    if !trimmed.is_empty()
        && !trimmed.contains(['/', '\\'])
        && let Some(dir) = themes_dir
    {
        let candidate = dir.join(format!("{trimmed}.toml"));
        if candidate.is_file() {
            let theme = Theme::load_file(&candidate)
                .with_context(|| format!("failed to load theme `{}`", candidate.display()))?;
            let config_value = if themes_dir_is_config_local {
                trimmed.to_owned()
            } else {
                candidate.display().to_string()
            };
            return Ok((trimmed.to_owned(), theme, config_value));
        }
    }

    let path = Path::new(trimmed);
    if path.is_file() {
        let theme = Theme::load_file(path)
            .with_context(|| format!("failed to load theme `{}`", path.display()))?;
        let display_name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or(trimmed)
            .to_owned();
        return Ok((display_name, theme, trimmed.to_owned()));
    }

    let available: Vec<String> = discover_themes(themes_dir)
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    Err(anyhow!(
        "unknown theme `{trimmed}` (available: {})",
        available.join(", ")
    ))
}

#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    pub width: u16,
    pub theme: &'a Theme,
    pub expanded: bool,
}

pub(crate) fn fg_only(style: Style) -> Style {
    style
        .fg
        .map_or_else(Style::default, |fg| Style::default().fg(fg))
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
