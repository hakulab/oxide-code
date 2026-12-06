//! Semantic color palette, TOML theme loading, and rendering context for the terminal UI.

use std::path::Path;

use anyhow::{Context as _, Result, bail};
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};

use ox_core::config::SegmentStyle;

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
    /// Overlay dialog and selection list styles.
    pub overlay: OverlayTheme,
    /// Optional statusline segment style overrides.
    pub statusline: StatusLineTheme,
    /// Optional TUI layout, input, and chrome defaults bundled with the theme.
    pub tui: Option<TuiConfigPatch>,
}

/// Window chrome, borders, muted labels, and status bar styles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChromeTheme {
    /// Border style for panes and cards.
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
        apply_optional_style(&mut self.border, patch.border.as_ref())?;
        apply_optional_style(&mut self.border_focused, patch.border_focused.as_ref())?;
        apply_optional_style(&mut self.muted, patch.muted.as_ref())?;
        apply_optional_style(&mut self.status_bar, patch.status_bar.as_ref())?;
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
        apply_optional_style(&mut self.user_prefix, patch.user_prefix.as_ref())?;
        apply_optional_style(&mut self.user_body, patch.user_body.as_ref())?;
        apply_optional_style(&mut self.thinking_prefix, patch.thinking_prefix.as_ref())?;
        apply_optional_style(&mut self.thinking_body, patch.thinking_body.as_ref())?;
        apply_optional_style(&mut self.assistant_prefix, patch.assistant_prefix.as_ref())?;
        apply_optional_style(&mut self.assistant_body, patch.assistant_body.as_ref())?;
        apply_optional_style(&mut self.system, patch.system.as_ref())?;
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
        apply_optional_style(&mut self.running, patch.running.as_ref())?;
        apply_optional_style(&mut self.ok, patch.ok.as_ref())?;
        apply_optional_style(&mut self.error, patch.error.as_ref())?;
        apply_optional_style(&mut self.body, patch.body.as_ref())?;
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
        apply_optional_style(&mut self.heading, patch.heading.as_ref())?;
        apply_optional_style(&mut self.bullet, patch.bullet.as_ref())?;
        apply_optional_style(&mut self.inline_code, patch.inline_code.as_ref())?;
        apply_optional_style(&mut self.link, patch.link.as_ref())?;
        apply_optional_style(&mut self.code_block, patch.code_block.as_ref())?;
        apply_optional_style(&mut self.code_fence, patch.code_fence.as_ref())?;
        apply_optional_style(&mut self.blockquote, patch.blockquote.as_ref())?;
        apply_optional_style(&mut self.rule, patch.rule.as_ref())?;
        apply_optional_style(&mut self.table_border, patch.table_border.as_ref())?;
        apply_optional_style(&mut self.table_header, patch.table_header.as_ref())?;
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
        apply_optional_style(&mut self.keyword, patch.keyword.as_ref())?;
        apply_optional_style(&mut self.string, patch.string.as_ref())?;
        apply_optional_style(&mut self.comment, patch.comment.as_ref())?;
        apply_optional_style(&mut self.number, patch.number.as_ref())?;
        apply_optional_style(&mut self.type_name, patch.type_name.as_ref())?;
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
        apply_optional_style(&mut self.title, patch.title.as_ref())?;
        apply_optional_style(&mut self.selected, patch.selected.as_ref())?;
        apply_optional_style(&mut self.item, patch.item.as_ref())?;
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
        apply_optional_slot(&mut self.model, patch.model.as_ref())?;
        apply_optional_slot(&mut self.expanded, patch.expanded.as_ref())?;
        apply_optional_slot(&mut self.command, patch.command.as_ref())?;
        Ok(())
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::load_builtin_root(CATPPUCCIN_MOCHA_TOML)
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
        match name.trim().to_ascii_lowercase().as_str() {
            "catppuccin-mocha" => Some(Self::load_builtin_root(CATPPUCCIN_MOCHA_TOML)),
            "catppuccin-latte" => Some(Self::load_builtin_root(CATPPUCCIN_LATTE_TOML)),
            "material-dark" => Some(Self::load_builtin_root(MATERIAL_DARK_TOML)),
            "ansi" => Some(Self::load_builtin_root(ANSI_TOML)),
            _ => None,
        }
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

/// Resolves a [`SegmentStyle`] into a Ratatui [`Style`], ignoring unrecognized color strings.
#[must_use]
pub(crate) fn resolve_segment_style(spec: &SegmentStyle) -> Style {
    let mut style = Style::default();
    if let Some(fg) = spec.fg.as_deref().and_then(|raw| parse_color(raw).ok()) {
        style = style.fg(fg);
    }
    if let Some(bg) = spec.bg.as_deref().and_then(|raw| parse_color(raw).ok()) {
        style = style.bg(bg);
    }
    style = apply_modifier(style, Modifier::BOLD, spec.bold);
    style = apply_modifier(style, Modifier::ITALIC, spec.italic);
    style = apply_modifier(style, Modifier::DIM, spec.dim);
    style = apply_modifier(style, Modifier::UNDERLINED, spec.underlined);
    style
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
mod tests {
    use indoc::indoc;
    use ratatui::style::{Color, Modifier};

    use ox_core::config::SegmentStyle;

    use super::{
        MarkdownThemePatch, RenderCtx, StatusLineThemePatch, StyleSpec, Theme, ThemePatch,
        parse_color, resolve_segment_style,
    };

    #[test]
    fn default_theme_sets_distinct_semantic_styles() {
        let theme = Theme::default();
        assert_eq!(
            theme.message.user_prefix.fg,
            Some(Color::Rgb(0x74, 0xc7, 0xec))
        );
        assert_eq!(
            theme.message.user_body.fg,
            Some(Color::Rgb(0xcd, 0xd6, 0xf4))
        );
        assert_eq!(
            theme.message.assistant_prefix.fg,
            Some(Color::Rgb(0xa6, 0xe3, 0xa1))
        );
        assert_eq!(theme.tool.error.fg, Some(Color::Rgb(0xf3, 0x8b, 0xa8)));
        assert_eq!(
            theme.chrome.status_bar.bg,
            Some(Color::Rgb(0x31, 0x32, 0x44))
        );
        assert_eq!(
            theme.markdown.inline_code.bg,
            Some(Color::Rgb(0x31, 0x32, 0x44))
        );
        assert_eq!(theme.markdown.link.fg, Some(Color::Rgb(0x89, 0xb4, 0xfa)));
        assert!(
            theme
                .markdown
                .link
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
    }

    #[test]
    fn builtin_names_lists_all_curated_palettes() {
        assert_eq!(
            Theme::builtin_names(),
            &[
                "catppuccin-mocha",
                "catppuccin-latte",
                "material-dark",
                "ansi",
            ]
        );
    }

    #[test]
    fn by_name_resolves_builtin_palettes_and_rejects_unknown() {
        let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");
        let latte = Theme::by_name("Catppuccin-Latte").expect("catppuccin-latte should load");
        let material = Theme::by_name("material-dark").expect("material-dark should load");
        let ansi = Theme::by_name("ansi").expect("ansi should load");

        assert_eq!(mocha, Theme::default());
        assert_eq!(
            mocha.chrome.border_focused.fg,
            Some(Color::Rgb(0xb4, 0xbe, 0xfe))
        );
        assert_eq!(
            mocha.chrome.status_bar.bg,
            Some(Color::Rgb(0x31, 0x32, 0x44))
        );
        assert_eq!(
            latte.chrome.border_focused.fg,
            Some(Color::Rgb(0x72, 0x87, 0xfd))
        );
        assert_eq!(
            latte.chrome.status_bar.bg,
            Some(Color::Rgb(0xcc, 0xd0, 0xda))
        );
        assert_eq!(
            material.chrome.border_focused.fg,
            Some(Color::Rgb(0xd0, 0xbc, 0xff))
        );
        assert_eq!(
            material.markdown.link.fg,
            Some(Color::Rgb(0xa8, 0xc7, 0xfa))
        );
        assert_eq!(ansi.message.user_prefix.fg, Some(Color::Cyan));
        assert_eq!(ansi.markdown.link.fg, Some(Color::Cyan));
        assert!(
            ansi.markdown
                .link
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_ne!(mocha, latte);
        assert_ne!(mocha, material);
        assert_ne!(mocha, ansi);
        assert_eq!(Theme::by_name("unknown-palette"), None);
    }

    #[test]
    fn from_toml_applies_partial_overrides_on_base_palette() {
        let toml = indoc! {r##"
            inherits = "catppuccin-mocha"

            [message.user_prefix]
            fg = "#ff00aa"
            bold = false
            italic = true

            [chrome.status_bar]
            fg = "white"
            bg = "blue"
            underlined = true
        "##};

        let theme = Theme::from_toml(toml).expect("valid TOML theme should parse");
        let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");

        // Overridden fields
        assert_eq!(
            theme.message.user_prefix.fg,
            Some(Color::Rgb(0xff, 0x00, 0xaa))
        );
        assert!(
            !theme
                .message
                .user_prefix
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            theme
                .message
                .user_prefix
                .add_modifier
                .contains(Modifier::ITALIC)
        );
        assert_eq!(theme.chrome.status_bar.fg, Some(Color::White));
        assert_eq!(theme.chrome.status_bar.bg, Some(Color::Blue));
        assert!(
            theme
                .chrome
                .status_bar
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );

        // Unspecified fields inherit from base
        assert_eq!(
            theme.message.assistant_prefix,
            mocha.message.assistant_prefix
        );
        assert_eq!(theme.markdown.heading, mocha.markdown.heading);
    }

    #[test]
    fn from_toml_applies_statusline_overrides_and_leaves_builtin_defaults_unset() {
        let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");
        assert_eq!(mocha.statusline.model, None);
        assert_eq!(mocha.statusline.expanded, None);
        assert_eq!(mocha.statusline.command, None);

        let toml = indoc! {r##"
            inherits = "catppuccin-mocha"

            [statusline.model]
            fg = "#1e1e2e"
            bg = "#cba6f7"
            bold = false

            [statusline.expanded]
            fg = "yellow"
            dim = true

            [statusline.command]
            fg = "#1e1e2e"
            bg = "#a6e3a1"
            italic = true
        "##};

        let mut theme = Theme::from_toml(toml).expect("statusline theme overrides should parse");
        let model = theme.statusline.model.expect("model override");
        assert_eq!(model.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
        assert_eq!(model.bg, Some(Color::Rgb(0xcb, 0xa6, 0xf7)));
        assert!(model.sub_modifier.contains(Modifier::BOLD));

        let expanded = theme.statusline.expanded.expect("expanded override");
        assert_eq!(expanded.fg, Some(Color::Yellow));
        assert!(expanded.add_modifier.contains(Modifier::DIM));

        let command = theme.statusline.command.expect("command override");
        assert_eq!(command.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
        assert_eq!(command.bg, Some(Color::Rgb(0xa6, 0xe3, 0xa1)));
        assert!(command.add_modifier.contains(Modifier::ITALIC));

        // Applying a child patch preserves untouched properties in existing slots.
        let child_patch = ThemePatch {
            statusline: Some(StatusLineThemePatch {
                model: Some(StyleSpec {
                    italic: Some(true),
                    ..StyleSpec::default()
                }),
                ..StatusLineThemePatch::default()
            }),
            ..ThemePatch::default()
        };
        theme.apply(&child_patch).expect("child patch should apply");
        let merged_model = theme.statusline.model.expect("merged model override");
        assert_eq!(merged_model.bg, Some(Color::Rgb(0xcb, 0xa6, 0xf7)));
        assert!(merged_model.add_modifier.contains(Modifier::ITALIC));

        // resolve_segment_style resolves valid colors and ignores unrecognized color names.
        let resolved = resolve_segment_style(&SegmentStyle {
            fg: Some("#ff00aa".into()),
            bg: Some("not-a-color".into()),
            bold: Some(true),
            dim: Some(false),
            italic: None,
            underlined: Some(true),
        });
        assert_eq!(resolved.fg, Some(Color::Rgb(0xff, 0x00, 0xaa)));
        assert_eq!(resolved.bg, None);
        assert!(resolved.add_modifier.contains(Modifier::BOLD));
        assert!(resolved.add_modifier.contains(Modifier::UNDERLINED));
        assert!(resolved.sub_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn from_toml_rejects_unknown_base_and_invalid_hex() {
        let bad_base = indoc! {r#"
            inherits = "solarized"
        "#};
        let err = Theme::from_toml(bad_base).expect_err("unknown parent should fail");
        assert!(err.to_string().contains("unknown inherited theme"));

        let short_hex = indoc! {r##"
            [markdown.heading]
            fg = "#fff"
        "##};
        let err = Theme::from_toml(short_hex).expect_err("short hex should fail");
        assert!(err.to_string().contains("invalid hex color"));

        let non_hex = indoc! {r##"
            [markdown.heading]
            fg = "#zzzzzz"
        "##};
        let err = Theme::from_toml(non_hex).expect_err("non-hex digits should fail");
        assert!(err.to_string().contains("invalid hex color"));

        let unknown_name = indoc! {r#"
            [markdown.heading]
            fg = "chartreuse"
        "#};
        let err = Theme::from_toml(unknown_name).expect_err("unknown ANSI color should fail");
        assert!(err.to_string().contains("unknown color"));
    }

    #[test]
    fn load_file_reads_toml_theme_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("custom.toml");
        let toml = indoc! {r##"
            inherits = "catppuccin-latte"

            [markdown.blockquote]
            fg = "#123456"
            dim = true
        "##};
        std::fs::write(&path, toml).expect("theme file should be written");

        let theme = Theme::load_file(&path).expect("theme file should load");
        let latte = Theme::by_name("catppuccin-latte").expect("catppuccin-latte should load");
        assert_eq!(
            theme.markdown.blockquote.fg,
            Some(Color::Rgb(0x12, 0x34, 0x56))
        );
        assert!(
            theme
                .markdown
                .blockquote
                .add_modifier
                .contains(Modifier::DIM)
        );
        assert_eq!(theme.chrome.border, latte.chrome.border);
    }

    #[test]
    fn theme_patch_roundtrips_through_toml_serialization() {
        let patch = ThemePatch {
            inherits: Some("catppuccin-mocha".to_owned()),
            markdown: Some(MarkdownThemePatch {
                rule: Some(StyleSpec {
                    fg: Some("#6c7086".to_owned()),
                    ..StyleSpec::default()
                }),
                ..MarkdownThemePatch::default()
            }),
            ..ThemePatch::default()
        };

        let serialized = toml::to_string(&patch).expect("ThemePatch should serialize");
        let parsed: ThemePatch =
            toml::from_str(&serialized).expect("ThemePatch should deserialize");
        assert_eq!(parsed, patch);
    }

    #[test]
    fn render_ctx_carries_width_theme_and_expanded_flag() {
        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 80,
            theme: &theme,
            expanded: true,
        };
        assert_eq!(ctx.width, 80);
        assert!(ctx.expanded);
        assert_eq!(ctx.theme, &theme);
    }

    #[test]
    fn parse_color_handles_hex_and_named_ansi_colors() {
        assert_eq!(
            parse_color("#1a2b3c").expect("hex should parse"),
            Color::Rgb(0x1a, 0x2b, 0x3c)
        );
        assert_eq!(
            parse_color("dark-gray").expect("dark-gray should parse"),
            Color::DarkGray
        );
        assert_eq!(
            parse_color("light_cyan").expect("light_cyan should parse"),
            Color::LightCyan
        );
        assert_eq!(
            parse_color("reset").expect("reset should parse"),
            Color::Reset
        );
    }

    #[test]
    fn from_toml_parses_theme_tui_defaults_and_user_overrides_win() {
        let theme_toml = indoc! {r#"
            inherits = "catppuccin-mocha"

            [tui.layout]
            slots = ["header", "transcript", "input", "statusline", "hints"]
            padding_x = 2

            [tui.input]
            border = "rounded"
            prompt = "» "

            [tui.chrome]
            message_style = "box"
            tool_style = "card"
            density = "relaxed"
            show_dividers = true
        "#};
        let user_toml = indoc! {r#"
            [input]
            border = "none"

            [chrome]
            density = "compact"
            show_dividers = false
        "#};

        let theme = Theme::from_toml(theme_toml).expect("theme with [tui] defaults should parse");
        let user_patch: crate::style::config::TuiConfigPatch =
            toml::from_str(user_toml).expect("user tui patch should parse");
        let resolved =
            crate::style::config::resolve_tui_config(theme.tui_overrides(), None, &user_patch);

        assert!(theme.tui_overrides().is_some());
        assert_eq!(
            resolved.layout.slots,
            vec![
                crate::style::config::LayoutSlot::Header,
                crate::style::config::LayoutSlot::Transcript,
                crate::style::config::LayoutSlot::Input,
                crate::style::config::LayoutSlot::Statusline,
                crate::style::config::LayoutSlot::Hints,
            ]
        );
        assert_eq!(resolved.layout.padding_x, 2);
        assert_eq!(
            resolved.input.border,
            crate::style::config::InputBorderStyle::None
        );
        assert_eq!(resolved.input.prompt, "» ");
        assert_eq!(
            resolved.chrome.message_style,
            crate::style::config::MessageStyle::Box
        );
        assert_eq!(
            resolved.chrome.tool_style,
            crate::style::config::ToolStyle::Card
        );
        assert_eq!(
            resolved.chrome.density,
            crate::style::config::Density::Compact
        );
        assert!(!resolved.chrome.show_dividers);
    }

    #[test]
    fn default_theme_defers_tui_defaults_to_tui_preset() {
        assert!(Theme::default().tui_overrides().is_none());
    }

    #[test]
    fn inherits_supports_builtin_and_file_paths_and_detects_cycles() {
        let partial = indoc! {r##"
            inherits = "ansi"

            [message.user_prefix]
            fg = "#00ffaa"

            [tui.input]
            border = "rounded"
        "##};
        let theme = Theme::from_toml(partial).expect("inherits ansi should parse");
        assert_eq!(
            theme.message.user_prefix.fg,
            Some(Color::Rgb(0x00, 0xff, 0xaa))
        );
        let resolved = crate::style::config::resolve_tui_config(
            None,
            None,
            theme
                .tui_overrides()
                .expect("inherited [tui] should be present"),
        );
        assert_eq!(
            resolved.input.border,
            crate::style::config::InputBorderStyle::Rounded
        );
        assert_eq!(
            resolved.chrome.density,
            crate::style::config::Density::Normal
        );

        let dir = tempfile::tempdir().expect("tempdir should be created");
        let parent_path = dir.path().join("parent.toml");
        let child_path = dir.path().join("child.toml");
        std::fs::write(
            &parent_path,
            indoc! {r#"
                inherits = "catppuccin-mocha"

                [tui.chrome]
                density = "relaxed"
            "#},
        )
        .expect("write parent theme");
        std::fs::write(
            &child_path,
            indoc! {r#"
                inherits = "parent.toml"

                [tui.input]
                border = "none"
            "#},
        )
        .expect("write child theme");

        let child = Theme::load_file(&child_path).expect("child theme should load");
        let child_tui = crate::style::config::resolve_tui_config(
            None,
            None,
            child.tui_overrides().expect("child should inherit [tui]"),
        );
        assert_eq!(
            child_tui.chrome.density,
            crate::style::config::Density::Relaxed
        );
        assert_eq!(
            child_tui.input.border,
            crate::style::config::InputBorderStyle::None
        );

        let cycle_a = dir.path().join("a.toml");
        let cycle_b = dir.path().join("b.toml");
        std::fs::write(&cycle_a, r#"inherits = "b.toml""#).expect("write a.toml");
        std::fs::write(&cycle_b, r#"inherits = "a.toml""#).expect("write b.toml");

        let err = Theme::load_file(&cycle_a).expect_err("inheritance cycle must fail");
        assert!(err.to_string().contains("cycle"));
    }

    #[test]
    fn builtin_palettes_define_table_and_syntax_highlight_tokens() {
        for name in Theme::builtin_names() {
            let theme = Theme::by_name(name).expect("built-in palette should load");
            let tokens = [
                ("markdown.link", theme.markdown.link),
                ("markdown.table_border", theme.markdown.table_border),
                ("markdown.table_header", theme.markdown.table_header),
                ("code.keyword", theme.code.keyword),
                ("code.string", theme.code.string),
                ("code.comment", theme.code.comment),
                ("code.number", theme.code.number),
                ("code.type", theme.code.type_name),
            ];

            for (token, style) in tokens {
                assert_ne!(
                    style,
                    ratatui::style::Style::default(),
                    "palette `{name}` should define style for `{token}`"
                );
            }
        }
    }

    #[test]
    fn from_toml_overrides_table_and_code_tokens_and_inherits_remaining() {
        let toml = indoc! {r##"
            inherits = "catppuccin-mocha"

            [markdown.table_border]
            fg = "#112233"

            [code.keyword]
            fg = "#abcdef"
            bold = true

            [code.type]
            fg = "#fedcba"
        "##};

        let theme = Theme::from_toml(toml).expect("partial override TOML should parse");
        let base = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");

        assert_eq!(
            theme.markdown.table_border.fg,
            Some(Color::Rgb(0x11, 0x22, 0x33))
        );
        assert_eq!(theme.code.keyword.fg, Some(Color::Rgb(0xab, 0xcd, 0xef)));
        assert!(theme.code.keyword.add_modifier.contains(Modifier::BOLD));
        assert_eq!(theme.code.type_name.fg, Some(Color::Rgb(0xfe, 0xdc, 0xba)));

        assert_eq!(theme.markdown.table_header, base.markdown.table_header);
        assert_eq!(theme.code.string, base.code.string);
        assert_eq!(theme.code.comment, base.code.comment);
        assert_eq!(theme.code.number, base.code.number);
    }

    #[test]
    fn rgb_palettes_do_not_inherit_ansi_modifiers() {
        for name in ["catppuccin-mocha", "catppuccin-latte", "material-dark"] {
            let theme = Theme::by_name(name).expect("rgb palette should load");
            assert!(
                !theme.chrome.border.add_modifier.contains(Modifier::DIM),
                "{name} chrome.border should not inherit DIM from ansi.toml"
            );
            assert!(
                !theme.chrome.muted.add_modifier.contains(Modifier::DIM),
                "{name} chrome.muted should not inherit DIM from ansi.toml"
            );
            assert!(
                !theme.code.keyword.add_modifier.contains(Modifier::BOLD),
                "{name} code.keyword should not inherit BOLD from ansi.toml"
            );
        }
    }
}
