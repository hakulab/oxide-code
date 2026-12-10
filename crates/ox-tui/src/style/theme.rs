//! Semantic color palette, TOML theme loading, and rendering context for the terminal UI.

use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context as _, Result, bail};
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};

use crate::style::config::TuiConfigPatch;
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

static CATPPUCCIN_MOCHA_THEME: LazyLock<Theme> =
    LazyLock::new(|| Theme::load_builtin_root(CATPPUCCIN_MOCHA_TOML));
static CATPPUCCIN_LATTE_THEME: LazyLock<Theme> =
    LazyLock::new(|| Theme::load_builtin_root(CATPPUCCIN_LATTE_TOML));
static MATERIAL_DARK_THEME: LazyLock<Theme> =
    LazyLock::new(|| Theme::load_builtin_root(MATERIAL_DARK_TOML));
static ANSI_THEME: LazyLock<Theme> = LazyLock::new(|| Theme::load_builtin_root(ANSI_TOML));

/// Semantic styles used across the TUI transcript, overlays, input box, and status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    /// Window chrome, borders, muted labels, and status bar styles.
    pub chrome: ChromeTheme,
    /// User, thinking, assistant, and system message styles.
    pub message: MessageTheme,
    /// Tool execution status and body styles.
    pub tool: ToolTheme,
    /// Markdown block and inline formatting styles.
    pub markdown: MarkdownTheme,
    /// Syntax highlighting token styles for fenced code blocks.
    pub code: CodeTheme,
    /// Unified diff added and removed line styles.
    pub diff: DiffTheme,
    /// Overlay dialog and selection list styles.
    pub overlay: OverlayTheme,
    /// Optional statusline segment style overrides.
    pub statusline: StatusLineTheme,
    /// Optional TUI layout, input, and chrome defaults bundled with the theme.
    pub tui: Option<TuiConfigPatch>,
}

macro_rules! apply_style_fields {
    ($self:expr, $patch:expr, $apply_fn:ident, [$($field:ident),+ $(,)?]) => {
        $(
            $apply_fn(&mut $self.$field, $patch.$field.as_ref())?;
        )+
    };
}

/// Window chrome, borders, muted labels, and status bar styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChromeTheme {
    /// Border style for unfocused panes and dividers.
    pub border: Style,
    /// Focused border style for active input or overlay panes.
    pub border_focused: Style,
    /// Muted placeholder or secondary metadata text.
    pub muted: Style,
    /// Status bar background and foreground.
    pub status_bar: Style,
}

impl ChromeTheme {
    /// Applies a partial chrome patch onto this section.
    pub fn apply(&mut self, patch: &ChromeThemePatch) -> Result<()> {
        apply_style_fields!(
            self,
            patch,
            apply_optional_style,
            [border, border_focused, muted, status_bar]
        );
        Ok(())
    }
}

/// User, thinking, assistant, and system message styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageTheme {
    /// Prefix label for user prompts.
    pub user_prefix: Style,
    /// Body text for user prompts.
    pub user_body: Style,
    /// Prefix label for model reasoning.
    pub thinking_prefix: Style,
    /// Body text for model reasoning.
    pub thinking_body: Style,
    /// Prefix label for assistant responses.
    pub assistant_prefix: Style,
    /// Body text for assistant responses.
    pub assistant_body: Style,
    /// System notice or harness error text.
    pub system: Style,
}

impl MessageTheme {
    /// Applies a partial message patch onto this section.
    pub fn apply(&mut self, patch: &MessageThemePatch) -> Result<()> {
        apply_style_fields!(
            self,
            patch,
            apply_optional_style,
            [
                user_prefix,
                user_body,
                thinking_prefix,
                thinking_body,
                assistant_prefix,
                assistant_body,
                system,
            ]
        );
        Ok(())
    }
}

/// Tool execution status and body styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolTheme {
    /// Running tool status label.
    pub running: Style,
    /// Successful tool status label.
    pub ok: Style,
    /// Failed tool status label.
    pub error: Style,
    /// Indented tool arguments and output body.
    pub body: Style,
}

impl ToolTheme {
    /// Applies a partial tool patch onto this section.
    pub fn apply(&mut self, patch: &ToolThemePatch) -> Result<()> {
        apply_style_fields!(
            self,
            patch,
            apply_optional_style,
            [running, ok, error, body]
        );
        Ok(())
    }
}

/// Markdown block and inline formatting styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkdownTheme {
    /// Markdown heading lines.
    pub heading: Style,
    /// Markdown list bullet markers.
    pub bullet: Style,
    /// Markdown inline code spans.
    pub inline_code: Style,
    /// Markdown links, bare URLs, and issue references.
    pub link: Style,
    /// Markdown fenced code block body.
    pub code_block: Style,
    /// Markdown fenced code block border and language tag.
    pub code_fence: Style,
    /// Markdown blockquote prefix and body.
    pub blockquote: Style,
    /// Markdown thematic break horizontal rule.
    pub rule: Style,
    /// Markdown table box-drawing borders.
    pub table_border: Style,
    /// Markdown table header cells.
    pub table_header: Style,
}

impl MarkdownTheme {
    /// Applies a partial markdown patch onto this section.
    pub fn apply(&mut self, patch: &MarkdownThemePatch) -> Result<()> {
        apply_style_fields!(
            self,
            patch,
            apply_optional_style,
            [
                heading,
                bullet,
                inline_code,
                link,
                code_block,
                code_fence,
                blockquote,
                rule,
                table_border,
                table_header,
            ]
        );
        Ok(())
    }
}

/// Syntax highlighting token styles for fenced code blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeTheme {
    /// Syntax-highlighted keywords in fenced code blocks.
    pub keyword: Style,
    /// Syntax-highlighted strings in fenced code blocks.
    pub string: Style,
    /// Syntax-highlighted comments in fenced code blocks.
    pub comment: Style,
    /// Syntax-highlighted numbers in fenced code blocks.
    pub number: Style,
    /// Syntax-highlighted types in fenced code blocks.
    pub type_name: Style,
}

impl CodeTheme {
    /// Applies a partial code-highlighting patch onto this section.
    pub fn apply(&mut self, patch: &CodeThemePatch) -> Result<()> {
        apply_style_fields!(
            self,
            patch,
            apply_optional_style,
            [keyword, string, comment, number, type_name]
        );
        Ok(())
    }
}

/// Unified diff added and removed line styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffTheme {
    /// Added diff lines and header `+N` stats.
    pub added: Style,
    /// Removed diff lines and header `-M` stats.
    pub removed: Style,
}

impl DiffTheme {
    /// Applies a partial diff patch onto this section.
    pub fn apply(&mut self, patch: &DiffThemePatch) -> Result<()> {
        apply_style_fields!(self, patch, apply_optional_style, [added, removed]);
        Ok(())
    }
}

/// Overlay dialog and selection list styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayTheme {
    /// Overlay title and prompt text.
    pub title: Style,
    /// Highlighted item in an overlay list or confirmation bar.
    pub selected: Style,
    /// Unselected item in an overlay list or confirmation bar.
    pub item: Style,
}

impl OverlayTheme {
    /// Applies a partial overlay patch onto this section.
    pub fn apply(&mut self, patch: &OverlayThemePatch) -> Result<()> {
        apply_style_fields!(self, patch, apply_optional_style, [title, selected, item]);
        Ok(())
    }
}

/// Optional statusline segment style overrides.
///
/// Unspecified slots (`None`) fall back to each statusline layout's built-in theme defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusLineTheme {
    /// Optional override for the `model` segment.
    pub model: Option<Style>,
    /// Optional override for the `expanded` segment.
    pub expanded: Option<Style>,
    /// Optional override for `{ command = [...] }` segments.
    pub command: Option<Style>,
}

impl StatusLineTheme {
    /// Applies a partial statusline patch onto this section.
    pub fn apply(&mut self, patch: &StatusLineThemePatch) -> Result<()> {
        apply_style_fields!(self, patch, apply_optional_slot, [model, expanded, command]);
        Ok(())
    }
}

impl Default for Theme {
    fn default() -> Self {
        CATPPUCCIN_MOCHA_THEME.clone()
    }
}

impl Theme {
    /// Returns an empty theme with unstyled slots, used as the root when loading built-in themes.
    fn empty() -> Self {
        Self {
            chrome: ChromeTheme::default(),
            message: MessageTheme::default(),
            tool: ToolTheme::default(),
            markdown: MarkdownTheme::default(),
            code: CodeTheme::default(),
            diff: DiffTheme::default(),
            overlay: OverlayTheme::default(),
            statusline: StatusLineTheme::default(),
            tui: None,
        }
    }

    /// Returns the optional `[tui]` defaults declared by this theme.
    #[must_use]
    pub const fn tui_overrides(&self) -> Option<&TuiConfigPatch> {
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

    fn load_builtin_root(toml: &str) -> Self {
        let patch: ThemePatch =
            toml::from_str(toml).expect("bundled built-in theme TOML must be valid");
        let mut theme = Self::empty();
        theme
            .apply(&patch)
            .expect("bundled built-in theme TOML must resolve cleanly");
        theme
    }

    /// Parses a TOML theme document, applying optional partial overrides onto a base palette.
    pub fn from_toml(input: &str) -> Result<Self> {
        load_inherited_toml::<ThemeLoader>(input)
    }

    /// Loads a TOML theme file from disk, resolving `inherits` against built-in palettes or
    /// relative / absolute theme file paths with cycle detection.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self> {
        load_inherited_file::<ThemeLoader>(path.as_ref())
    }

    /// Applies a partial [`ThemePatch`] onto this theme in place.
    pub fn apply(&mut self, patch: &ThemePatch) -> Result<()> {
        if let Some(chrome) = &patch.chrome {
            self.chrome.apply(chrome)?;
        }
        if let Some(message) = &patch.message {
            self.message.apply(message)?;
        }
        if let Some(tool) = &patch.tool {
            self.tool.apply(tool)?;
        }
        if let Some(markdown) = &patch.markdown {
            self.markdown.apply(markdown)?;
        }
        if let Some(code) = &patch.code {
            self.code.apply(code)?;
        }
        if let Some(diff) = &patch.diff {
            self.diff.apply(diff)?;
        }
        if let Some(overlay) = &patch.overlay {
            self.overlay.apply(overlay)?;
        }
        if let Some(statusline) = &patch.statusline {
            self.statusline.apply(statusline)?;
        }

        if let Some(tui_patch) = &patch.tui {
            match &mut self.tui {
                Some(existing) => existing.merge(tui_patch.clone()),
                None => self.tui = Some(tui_patch.clone()),
            }
        }

        Ok(())
    }
}

struct ThemeLoader;

impl InheritedToml for ThemeLoader {
    type Spec = ThemePatch;
    type Output = Theme;
    const KIND: &'static str = "theme";

    fn parent_ref(spec: &Self::Spec) -> Option<&str> {
        spec.inherits.as_deref()
    }

    fn load_builtin(name: &str) -> Option<Self::Output> {
        Theme::by_name(name)
    }

    fn default_base() -> Self::Output {
        Theme::default()
    }

    fn apply(mut base: Self::Output, spec: Self::Spec) -> Result<Self::Output> {
        base.apply(&spec)?;
        Ok(base)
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

/// Partial TOML overrides for [`ChromeTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChromeThemePatch {
    /// Border style override.
    pub border: Option<StyleSpec>,
    /// Focused border style override.
    pub border_focused: Option<StyleSpec>,
    /// Muted text style override.
    pub muted: Option<StyleSpec>,
    /// Status bar style override.
    pub status_bar: Option<StyleSpec>,
}

/// Partial TOML overrides for [`MessageTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageThemePatch {
    /// User prefix style override.
    pub user_prefix: Option<StyleSpec>,
    /// User body style override.
    pub user_body: Option<StyleSpec>,
    /// Thinking prefix style override.
    pub thinking_prefix: Option<StyleSpec>,
    /// Thinking body style override.
    pub thinking_body: Option<StyleSpec>,
    /// Assistant prefix style override.
    pub assistant_prefix: Option<StyleSpec>,
    /// Assistant body style override.
    pub assistant_body: Option<StyleSpec>,
    /// System notice style override.
    pub system: Option<StyleSpec>,
}

/// Partial TOML overrides for [`ToolTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolThemePatch {
    /// Running tool style override.
    pub running: Option<StyleSpec>,
    /// Successful tool style override.
    pub ok: Option<StyleSpec>,
    /// Failed tool style override.
    pub error: Option<StyleSpec>,
    /// Tool body style override.
    pub body: Option<StyleSpec>,
}

/// Partial TOML overrides for [`MarkdownTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkdownThemePatch {
    /// Markdown heading style override.
    pub heading: Option<StyleSpec>,
    /// Markdown bullet style override.
    pub bullet: Option<StyleSpec>,
    /// Markdown inline code style override.
    pub inline_code: Option<StyleSpec>,
    /// Markdown link style override.
    pub link: Option<StyleSpec>,
    /// Markdown fenced code block body style override.
    pub code_block: Option<StyleSpec>,
    /// Markdown fenced code block border style override.
    pub code_fence: Option<StyleSpec>,
    /// Markdown blockquote style override.
    pub blockquote: Option<StyleSpec>,
    /// Markdown thematic break style override.
    pub rule: Option<StyleSpec>,
    /// Markdown table border style override.
    pub table_border: Option<StyleSpec>,
    /// Markdown table header style override.
    pub table_header: Option<StyleSpec>,
}

/// Partial TOML overrides for [`CodeTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeThemePatch {
    /// Syntax-highlighted code keyword style override.
    pub keyword: Option<StyleSpec>,
    /// Syntax-highlighted code string style override.
    pub string: Option<StyleSpec>,
    /// Syntax-highlighted code comment style override.
    pub comment: Option<StyleSpec>,
    /// Syntax-highlighted code number style override.
    pub number: Option<StyleSpec>,
    /// Syntax-highlighted code type style override.
    #[serde(rename = "type")]
    pub type_name: Option<StyleSpec>,
}

/// Partial TOML overrides for [`DiffTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffThemePatch {
    /// Added diff line style override.
    pub added: Option<StyleSpec>,
    /// Removed diff line style override.
    pub removed: Option<StyleSpec>,
}

/// Partial TOML overrides for [`OverlayTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayThemePatch {
    /// Overlay title style override.
    pub title: Option<StyleSpec>,
    /// Highlighted overlay item style override.
    pub selected: Option<StyleSpec>,
    /// Unselected overlay item style override.
    pub item: Option<StyleSpec>,
}

/// Partial TOML overrides for [`StatusLineTheme`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusLineThemePatch {
    /// Model segment style override.
    pub model: Option<StyleSpec>,
    /// Expanded indicator segment style override.
    pub expanded: Option<StyleSpec>,
    /// Command segment style override.
    pub command: Option<StyleSpec>,
}

/// Serializable TOML theme definition supporting partial overrides on top of a built-in palette.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemePatch {
    /// Optional parent built-in theme name (see [`Theme::builtin_names`]) or file path inherited
    /// for both colors and `[tui]` defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherits: Option<String>,
    /// Window chrome and status bar overrides.
    pub chrome: Option<ChromeThemePatch>,
    /// User, thinking, assistant, and system message overrides.
    pub message: Option<MessageThemePatch>,
    /// Tool execution status and body overrides.
    pub tool: Option<ToolThemePatch>,
    /// Markdown block and inline formatting overrides.
    pub markdown: Option<MarkdownThemePatch>,
    /// Syntax highlighting token overrides.
    pub code: Option<CodeThemePatch>,
    /// Unified diff line overrides.
    pub diff: Option<DiffThemePatch>,
    /// Overlay dialog and selection list overrides.
    pub overlay: Option<OverlayThemePatch>,
    /// Optional statusline segment overrides.
    pub statusline: Option<StatusLineThemePatch>,
    /// Optional TUI layout, input, and chrome defaults bundled with the theme.
    pub tui: Option<TuiConfigPatch>,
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

fn apply_optional_style(target: &mut Style, spec: Option<&StyleSpec>) -> Result<()> {
    if let Some(spec) = spec {
        *target = apply_style_spec(*target, spec)?;
    }
    Ok(())
}

fn apply_optional_slot(target: &mut Option<Style>, spec: Option<&StyleSpec>) -> Result<()> {
    if let Some(spec) = spec {
        let base = target.unwrap_or_default();
        *target = Some(apply_style_spec(base, spec)?);
    }
    Ok(())
}

fn apply_style_spec(mut style: Style, spec: &StyleSpec) -> Result<Style> {
    if let Some(fg) = &spec.fg {
        style = style.fg(parse_color(fg)?);
    }
    if let Some(bg) = &spec.bg {
        style = style.bg(parse_color(bg)?);
    }
    style = apply_modifier(style, Modifier::BOLD, spec.bold);
    style = apply_modifier(style, Modifier::ITALIC, spec.italic);
    style = apply_modifier(style, Modifier::DIM, spec.dim);
    style = apply_modifier(style, Modifier::UNDERLINED, spec.underlined);
    Ok(style)
}

fn apply_modifier(style: Style, modifier: Modifier, enabled: Option<bool>) -> Style {
    match enabled {
        Some(true) => style.add_modifier(modifier),
        Some(false) => style.remove_modifier(modifier),
        None => style,
    }
}

fn parse_color(raw: &str) -> Result<Color> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() != 6 || !hex.is_ascii() {
            bail!("invalid hex color `{raw}`: expected `#RRGGBB`");
        }
        let r = u8::from_str_radix(&hex[0..2], 16)
            .with_context(|| format!("invalid hex color `{raw}`: expected `#RRGGBB`"))?;
        let g = u8::from_str_radix(&hex[2..4], 16)
            .with_context(|| format!("invalid hex color `{raw}`: expected `#RRGGBB`"))?;
        let b = u8::from_str_radix(&hex[4..6], 16)
            .with_context(|| format!("invalid hex color `{raw}`: expected `#RRGGBB`"))?;
        return Ok(Color::Rgb(r, g, b));
    }

    match trimmed.to_ascii_lowercase().as_str() {
        "black" => Ok(Color::Black),
        "red" => Ok(Color::Red),
        "green" => Ok(Color::Green),
        "yellow" => Ok(Color::Yellow),
        "blue" => Ok(Color::Blue),
        "magenta" => Ok(Color::Magenta),
        "cyan" => Ok(Color::Cyan),
        "gray" | "grey" => Ok(Color::Gray),
        "dark_gray" | "dark-gray" | "darkgray" => Ok(Color::DarkGray),
        "light_red" | "light-red" => Ok(Color::LightRed),
        "light_green" | "light-green" => Ok(Color::LightGreen),
        "light_yellow" | "light-yellow" => Ok(Color::LightYellow),
        "light_blue" | "light-blue" => Ok(Color::LightBlue),
        "light_magenta" | "light-magenta" => Ok(Color::LightMagenta),
        "light_cyan" | "light-cyan" => Ok(Color::LightCyan),
        "white" => Ok(Color::White),
        "reset" => Ok(Color::Reset),
        _ => bail!("unknown color `{raw}`: expected `#RRGGBB` hex or ANSI color name"),
    }
}

#[cfg(test)]
mod tests;
