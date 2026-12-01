//! Semantic color palette, TOML theme loading, and rendering context for the terminal UI.

use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};

const BUILTIN_THEME_NAMES: &[&str] = &["default", "catppuccin-mocha", "catppuccin-latte"];

/// Semantic styles used across the TUI transcript, overlays, input box, and status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    /// Border style for panes and cards.
    pub border: Style,
    /// Focused border style for active input or overlay panes.
    pub border_focused: Style,
    /// Muted placeholder or secondary metadata text.
    pub muted: Style,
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
    /// Running tool status label.
    pub tool_running: Style,
    /// Successful tool status label.
    pub tool_ok: Style,
    /// Failed tool status label.
    pub tool_error: Style,
    /// Indented tool arguments and output body.
    pub tool_body: Style,
    /// System notice or harness error text.
    pub system: Style,
    /// Markdown heading lines.
    pub md_heading: Style,
    /// Markdown list bullet markers.
    pub md_bullet: Style,
    /// Markdown inline code spans.
    pub md_inline_code: Style,
    /// Markdown fenced code block body.
    pub md_code_block: Style,
    /// Markdown fenced code block border and language tag.
    pub md_code_fence: Style,
    /// Markdown blockquote prefix and body.
    pub md_blockquote: Style,
    /// Markdown thematic break horizontal rule.
    pub md_rule: Style,
    /// Overlay title and prompt text.
    pub overlay_title: Style,
    /// Highlighted item in an overlay list or confirmation bar.
    pub overlay_selected: Style,
    /// Unselected item in an overlay list or confirmation bar.
    pub overlay_item: Style,
    /// Status bar background and foreground.
    pub status_bar: Style,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            border: Style::default().fg(Color::DarkGray),
            border_focused: Style::default().fg(Color::Cyan),
            muted: Style::default().fg(Color::DarkGray),
            user_prefix: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            user_body: Style::default().fg(Color::White),
            thinking_prefix: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            thinking_body: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            assistant_prefix: Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            assistant_body: Style::default(),
            tool_running: Style::default().fg(Color::Yellow),
            tool_ok: Style::default().fg(Color::Blue),
            tool_error: Style::default().fg(Color::Red),
            tool_body: Style::default().fg(Color::Gray),
            system: Style::default().fg(Color::Magenta),
            md_heading: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            md_bullet: Style::default().fg(Color::Cyan),
            md_inline_code: Style::default().fg(Color::Yellow),
            md_code_block: Style::default().fg(Color::Gray),
            md_code_fence: Style::default().fg(Color::DarkGray),
            md_blockquote: Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::ITALIC),
            md_rule: Style::default().fg(Color::DarkGray),
            overlay_title: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            overlay_selected: Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            overlay_item: Style::default(),
            status_bar: Style::default().fg(Color::Black).bg(Color::Gray),
        }
    }
}

impl Theme {
    /// Returns the names of all built-in palettes.
    pub const fn builtin_names() -> &'static [&'static str] {
        BUILTIN_THEME_NAMES
    }

    /// Returns a built-in palette by name, or `None` if unknown.
    pub fn by_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "default" => Some(Self::default()),
            "catppuccin-mocha" => Some(Self::catppuccin_mocha()),
            "catppuccin-latte" => Some(Self::catppuccin_latte()),
            _ => None,
        }
    }

    /// Returns the Catppuccin Mocha dark palette.
    pub fn catppuccin_mocha() -> Self {
        let base = Color::Rgb(0x1e, 0x1e, 0x2e);
        let surface0 = Color::Rgb(0x31, 0x32, 0x44);
        let surface1 = Color::Rgb(0x45, 0x47, 0x5a);
        let overlay0 = Color::Rgb(0x6c, 0x70, 0x86);
        let subtext0 = Color::Rgb(0xa6, 0xad, 0xc8);
        let text = Color::Rgb(0xcd, 0xd6, 0xf4);
        let lavender = Color::Rgb(0xb4, 0xbe, 0xfe);
        let blue = Color::Rgb(0x89, 0xb4, 0xfa);
        let sapphire = Color::Rgb(0x74, 0xc7, 0xec);
        let green = Color::Rgb(0xa6, 0xe3, 0xa1);
        let yellow = Color::Rgb(0xf9, 0xe2, 0xaf);
        let red = Color::Rgb(0xf3, 0x8b, 0xa8);
        let mauve = Color::Rgb(0xcb, 0xa6, 0xf7);

        Self {
            border: Style::default().fg(surface1),
            border_focused: Style::default().fg(lavender),
            muted: Style::default().fg(overlay0),
            user_prefix: Style::default().fg(sapphire).add_modifier(Modifier::BOLD),
            user_body: Style::default().fg(text),
            thinking_prefix: Style::default().fg(overlay0).add_modifier(Modifier::ITALIC),
            thinking_body: Style::default().fg(overlay0).add_modifier(Modifier::ITALIC),
            assistant_prefix: Style::default().fg(green).add_modifier(Modifier::BOLD),
            assistant_body: Style::default().fg(text),
            tool_running: Style::default().fg(yellow),
            tool_ok: Style::default().fg(blue),
            tool_error: Style::default().fg(red),
            tool_body: Style::default().fg(subtext0),
            system: Style::default().fg(mauve),
            md_heading: Style::default().fg(blue).add_modifier(Modifier::BOLD),
            md_bullet: Style::default().fg(blue),
            md_inline_code: Style::default().fg(yellow),
            md_code_block: Style::default().fg(subtext0),
            md_code_fence: Style::default().fg(overlay0),
            md_blockquote: Style::default().fg(subtext0).add_modifier(Modifier::ITALIC),
            md_rule: Style::default().fg(overlay0),
            overlay_title: Style::default().fg(blue).add_modifier(Modifier::BOLD),
            overlay_selected: Style::default()
                .fg(base)
                .bg(lavender)
                .add_modifier(Modifier::BOLD),
            overlay_item: Style::default().fg(text),
            status_bar: Style::default().fg(text).bg(surface0),
        }
    }

    /// Returns the Catppuccin Latte light palette.
    pub fn catppuccin_latte() -> Self {
        let base = Color::Rgb(0xef, 0xf1, 0xf5);
        let surface0 = Color::Rgb(0xcc, 0xd0, 0xda);
        let surface1 = Color::Rgb(0xbc, 0xc0, 0xcc);
        let overlay0 = Color::Rgb(0x9c, 0xa0, 0xb0);
        let subtext0 = Color::Rgb(0x6c, 0x6f, 0x85);
        let text = Color::Rgb(0x4c, 0x4f, 0x69);
        let lavender = Color::Rgb(0x72, 0x87, 0xfd);
        let blue = Color::Rgb(0x1e, 0x66, 0xf5);
        let sapphire = Color::Rgb(0x20, 0x9f, 0xb5);
        let green = Color::Rgb(0x40, 0xa0, 0x2b);
        let yellow = Color::Rgb(0xdf, 0x8e, 0x1d);
        let red = Color::Rgb(0xd2, 0x0f, 0x39);
        let mauve = Color::Rgb(0x88, 0x39, 0xef);

        Self {
            border: Style::default().fg(surface1),
            border_focused: Style::default().fg(lavender),
            muted: Style::default().fg(overlay0),
            user_prefix: Style::default().fg(sapphire).add_modifier(Modifier::BOLD),
            user_body: Style::default().fg(text),
            thinking_prefix: Style::default().fg(overlay0).add_modifier(Modifier::ITALIC),
            thinking_body: Style::default().fg(overlay0).add_modifier(Modifier::ITALIC),
            assistant_prefix: Style::default().fg(green).add_modifier(Modifier::BOLD),
            assistant_body: Style::default().fg(text),
            tool_running: Style::default().fg(yellow),
            tool_ok: Style::default().fg(blue),
            tool_error: Style::default().fg(red),
            tool_body: Style::default().fg(subtext0),
            system: Style::default().fg(mauve),
            md_heading: Style::default().fg(blue).add_modifier(Modifier::BOLD),
            md_bullet: Style::default().fg(blue),
            md_inline_code: Style::default().fg(yellow),
            md_code_block: Style::default().fg(subtext0),
            md_code_fence: Style::default().fg(overlay0),
            md_blockquote: Style::default().fg(subtext0).add_modifier(Modifier::ITALIC),
            md_rule: Style::default().fg(overlay0),
            overlay_title: Style::default().fg(blue).add_modifier(Modifier::BOLD),
            overlay_selected: Style::default()
                .fg(base)
                .bg(lavender)
                .add_modifier(Modifier::BOLD),
            overlay_item: Style::default().fg(text),
            status_bar: Style::default().fg(text).bg(surface0),
        }
    }

    /// Parses a TOML theme document, applying optional partial overrides onto a base palette.
    pub fn from_toml(input: &str) -> Result<Self> {
        let spec: ThemeFile = toml::from_str(input).context("failed to parse theme TOML")?;
        Self::from_file_spec(&spec)
    }

    /// Loads a TOML theme file from disk.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read theme file `{}`", path.display()))?;
        Self::from_toml(&content)
    }

    fn from_file_spec(spec: &ThemeFile) -> Result<Self> {
        let mut theme = match spec.base.as_deref() {
            Some(name) => {
                Self::by_name(name).ok_or_else(|| anyhow!("unknown base theme `{name}`"))?
            }

            None => Self::default(),
        };

        apply_optional_style(&mut theme.border, spec.border.as_ref())?;
        apply_optional_style(&mut theme.border_focused, spec.border_focused.as_ref())?;
        apply_optional_style(&mut theme.muted, spec.muted.as_ref())?;
        apply_optional_style(&mut theme.user_prefix, spec.user_prefix.as_ref())?;
        apply_optional_style(&mut theme.user_body, spec.user_body.as_ref())?;
        apply_optional_style(&mut theme.thinking_prefix, spec.thinking_prefix.as_ref())?;
        apply_optional_style(&mut theme.thinking_body, spec.thinking_body.as_ref())?;
        apply_optional_style(&mut theme.assistant_prefix, spec.assistant_prefix.as_ref())?;
        apply_optional_style(&mut theme.assistant_body, spec.assistant_body.as_ref())?;
        apply_optional_style(&mut theme.tool_running, spec.tool_running.as_ref())?;
        apply_optional_style(&mut theme.tool_ok, spec.tool_ok.as_ref())?;
        apply_optional_style(&mut theme.tool_error, spec.tool_error.as_ref())?;
        apply_optional_style(&mut theme.tool_body, spec.tool_body.as_ref())?;
        apply_optional_style(&mut theme.system, spec.system.as_ref())?;
        apply_optional_style(&mut theme.md_heading, spec.md_heading.as_ref())?;
        apply_optional_style(&mut theme.md_bullet, spec.md_bullet.as_ref())?;
        apply_optional_style(&mut theme.md_inline_code, spec.md_inline_code.as_ref())?;
        apply_optional_style(&mut theme.md_code_block, spec.md_code_block.as_ref())?;
        apply_optional_style(&mut theme.md_code_fence, spec.md_code_fence.as_ref())?;
        apply_optional_style(&mut theme.md_blockquote, spec.md_blockquote.as_ref())?;
        apply_optional_style(&mut theme.md_rule, spec.md_rule.as_ref())?;
        apply_optional_style(&mut theme.overlay_title, spec.overlay_title.as_ref())?;
        apply_optional_style(&mut theme.overlay_selected, spec.overlay_selected.as_ref())?;
        apply_optional_style(&mut theme.overlay_item, spec.overlay_item.as_ref())?;
        apply_optional_style(&mut theme.status_bar, spec.status_bar.as_ref())?;

        Ok(theme)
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

/// Serializable TOML theme definition supporting partial overrides on top of a built-in palette.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeFile {
    /// Optional base built-in palette name (`default`, `catppuccin-mocha`, `catppuccin-latte`).
    pub base: Option<String>,
    /// Border style override.
    pub border: Option<StyleSpec>,
    /// Focused border style override.
    pub border_focused: Option<StyleSpec>,
    /// Muted text style override.
    pub muted: Option<StyleSpec>,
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
    /// Running tool style override.
    pub tool_running: Option<StyleSpec>,
    /// Successful tool style override.
    pub tool_ok: Option<StyleSpec>,
    /// Failed tool style override.
    pub tool_error: Option<StyleSpec>,
    /// Tool body style override.
    pub tool_body: Option<StyleSpec>,
    /// System notice style override.
    pub system: Option<StyleSpec>,
    /// Markdown heading style override.
    pub md_heading: Option<StyleSpec>,
    /// Markdown bullet style override.
    pub md_bullet: Option<StyleSpec>,
    /// Markdown inline code style override.
    pub md_inline_code: Option<StyleSpec>,
    /// Markdown fenced code block body style override.
    pub md_code_block: Option<StyleSpec>,
    /// Markdown fenced code block border style override.
    pub md_code_fence: Option<StyleSpec>,
    /// Markdown blockquote style override.
    pub md_blockquote: Option<StyleSpec>,
    /// Markdown thematic break style override.
    pub md_rule: Option<StyleSpec>,
    /// Overlay title style override.
    pub overlay_title: Option<StyleSpec>,
    /// Highlighted overlay item style override.
    pub overlay_selected: Option<StyleSpec>,
    /// Unselected overlay item style override.
    pub overlay_item: Option<StyleSpec>,
    /// Status bar style override.
    pub status_bar: Option<StyleSpec>,
}

/// Read-only rendering parameters passed down to transcript and widget builders.
#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    /// Available content width in terminal columns.
    pub width: u16,
    /// Active semantic theme.
    pub theme: &'a Theme,
    /// Whether collapsible tool outputs are expanded.
    pub expanded: bool,
}

fn apply_optional_style(target: &mut Style, spec: Option<&StyleSpec>) -> Result<()> {
    if let Some(spec) = spec {
        *target = apply_style_spec(*target, spec)?;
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

    use super::{RenderCtx, StyleSpec, Theme, ThemeFile, parse_color};

    #[test]
    fn default_theme_sets_distinct_semantic_styles() {
        let theme = Theme::default();
        assert_eq!(theme.user_prefix.fg, Some(Color::Cyan));
        assert_eq!(theme.assistant_prefix.fg, Some(Color::Green));
        assert_eq!(theme.tool_error.fg, Some(Color::Red));
        assert_eq!(theme.status_bar.bg, Some(Color::Gray));
    }

    #[test]
    fn builtin_names_lists_all_curated_palettes() {
        assert_eq!(
            Theme::builtin_names(),
            &["default", "catppuccin-mocha", "catppuccin-latte"]
        );
    }

    #[test]
    fn by_name_resolves_builtin_palettes_and_rejects_unknown() {
        assert_eq!(Theme::by_name("default"), Some(Theme::default()));
        assert_eq!(
            Theme::by_name("catppuccin-mocha"),
            Some(Theme::catppuccin_mocha())
        );
        assert_eq!(
            Theme::by_name("Catppuccin-Latte"),
            Some(Theme::catppuccin_latte())
        );
        assert_eq!(Theme::by_name("unknown-palette"), None);
    }

    #[test]
    fn catppuccin_palettes_use_distinct_rgb_colors() {
        let mocha = Theme::catppuccin_mocha();
        let latte = Theme::catppuccin_latte();

        assert_eq!(mocha.border_focused.fg, Some(Color::Rgb(0xb4, 0xbe, 0xfe)));
        assert_eq!(mocha.status_bar.bg, Some(Color::Rgb(0x31, 0x32, 0x44)));
        assert_eq!(latte.border_focused.fg, Some(Color::Rgb(0x72, 0x87, 0xfd)));
        assert_eq!(latte.status_bar.bg, Some(Color::Rgb(0xcc, 0xd0, 0xda)));
        assert_ne!(mocha, latte);
    }

    #[test]
    fn from_toml_applies_partial_overrides_on_base_palette() {
        let toml = indoc! {r##"
            base = "catppuccin-mocha"

            [user_prefix]
            fg = "#ff00aa"
            bold = false
            italic = true

            [status_bar]
            fg = "white"
            bg = "blue"
            underlined = true
        "##};

        let theme = Theme::from_toml(toml).expect("valid TOML theme should parse");
        let mocha = Theme::catppuccin_mocha();

        // Overridden fields
        assert_eq!(theme.user_prefix.fg, Some(Color::Rgb(0xff, 0x00, 0xaa)));
        assert!(!theme.user_prefix.add_modifier.contains(Modifier::BOLD));
        assert!(theme.user_prefix.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(theme.status_bar.fg, Some(Color::White));
        assert_eq!(theme.status_bar.bg, Some(Color::Blue));
        assert!(theme.status_bar.add_modifier.contains(Modifier::UNDERLINED));

        // Unspecified fields inherit from base
        assert_eq!(theme.assistant_prefix, mocha.assistant_prefix);
        assert_eq!(theme.md_heading, mocha.md_heading);
    }

    #[test]
    fn from_toml_rejects_unknown_base_and_invalid_hex() {
        let bad_base = indoc! {r#"
            base = "solarized"
        "#};
        let err = Theme::from_toml(bad_base).expect_err("unknown base should fail");
        assert!(err.to_string().contains("unknown base theme"));

        let short_hex = indoc! {r##"
            [md_heading]
            fg = "#fff"
        "##};
        let err = Theme::from_toml(short_hex).expect_err("short hex should fail");
        assert!(err.to_string().contains("invalid hex color"));

        let non_hex = indoc! {r##"
            [md_heading]
            fg = "#zzzzzz"
        "##};
        let err = Theme::from_toml(non_hex).expect_err("non-hex digits should fail");
        assert!(err.to_string().contains("invalid hex color"));

        let unknown_name = indoc! {r#"
            [md_heading]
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
            base = "catppuccin-latte"

            [md_blockquote]
            fg = "#123456"
            dim = true
        "##};
        std::fs::write(&path, toml).expect("theme file should be written");

        let theme = Theme::load_file(&path).expect("theme file should load");
        assert_eq!(theme.md_blockquote.fg, Some(Color::Rgb(0x12, 0x34, 0x56)));
        assert!(theme.md_blockquote.add_modifier.contains(Modifier::DIM));
        assert_eq!(theme.border, Theme::catppuccin_latte().border);
    }

    #[test]
    fn theme_file_roundtrips_through_toml_serialization() {
        let file = ThemeFile {
            base: Some("catppuccin-mocha".to_owned()),
            md_rule: Some(StyleSpec {
                fg: Some("#6c7086".to_owned()),
                ..StyleSpec::default()
            }),
            ..ThemeFile::default()
        };

        let serialized = toml::to_string(&file).expect("ThemeFile should serialize");
        let parsed: ThemeFile = toml::from_str(&serialized).expect("ThemeFile should deserialize");
        assert_eq!(parsed, file);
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
}
