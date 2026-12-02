//! Semantic color palette, TOML theme loading, and rendering context for the terminal UI.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};

use crate::config::TuiConfigPatch;

const BUILTIN_THEME_NAMES: &[&str] = &["default", "catppuccin-mocha", "catppuccin-latte"];
const DEFAULT_TOML: &str = include_str!("../themes/default.toml");
const CATPPUCCIN_MOCHA_TOML: &str = include_str!("../themes/catppuccin-mocha.toml");
const CATPPUCCIN_LATTE_TOML: &str = include_str!("../themes/catppuccin-latte.toml");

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
    /// Markdown table box-drawing borders.
    pub md_table_border: Style,
    /// Markdown table header cells.
    pub md_table_header: Style,
    /// Syntax-highlighted keywords in fenced code blocks.
    pub md_code_keyword: Style,
    /// Syntax-highlighted strings in fenced code blocks.
    pub md_code_string: Style,
    /// Syntax-highlighted comments in fenced code blocks.
    pub md_code_comment: Style,
    /// Syntax-highlighted numbers in fenced code blocks.
    pub md_code_number: Style,
    /// Syntax-highlighted types in fenced code blocks.
    pub md_code_type: Style,
    /// Overlay title and prompt text.
    pub overlay_title: Style,
    /// Highlighted item in an overlay list or confirmation bar.
    pub overlay_selected: Style,
    /// Unselected item in an overlay list or confirmation bar.
    pub overlay_item: Style,
    /// Status bar background and foreground.
    pub status_bar: Style,
    /// Optional TUI layout, input, and chrome defaults bundled with the theme.
    pub tui: Option<TuiConfigPatch>,
}

impl Default for Theme {
    fn default() -> Self {
        Self::load_builtin_root(DEFAULT_TOML)
    }
}

impl Theme {
    /// Returns an empty theme with unstyled slots, used as the root when loading `default.toml`.
    fn empty() -> Self {
        Self {
            border: Style::default(),
            border_focused: Style::default(),
            muted: Style::default(),
            user_prefix: Style::default(),
            user_body: Style::default(),
            thinking_prefix: Style::default(),
            thinking_body: Style::default(),
            assistant_prefix: Style::default(),
            assistant_body: Style::default(),
            tool_running: Style::default(),
            tool_ok: Style::default(),
            tool_error: Style::default(),
            tool_body: Style::default(),
            system: Style::default(),
            md_heading: Style::default(),
            md_bullet: Style::default(),
            md_inline_code: Style::default(),
            md_code_block: Style::default(),
            md_code_fence: Style::default(),
            md_blockquote: Style::default(),
            md_rule: Style::default(),
            md_table_border: Style::default(),
            md_table_header: Style::default(),
            md_code_keyword: Style::default(),
            md_code_string: Style::default(),
            md_code_comment: Style::default(),
            md_code_number: Style::default(),
            md_code_type: Style::default(),
            overlay_title: Style::default(),
            overlay_selected: Style::default(),
            overlay_item: Style::default(),
            status_bar: Style::default(),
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
            "default" => Some(Self::default()),
            "catppuccin-mocha" => Some(Self::load_builtin(CATPPUCCIN_MOCHA_TOML)),
            "catppuccin-latte" => Some(Self::load_builtin(CATPPUCCIN_LATTE_TOML)),
            _ => None,
        }
    }

    fn load_builtin_root(toml: &str) -> Self {
        let spec: ThemeFile =
            toml::from_str(toml).expect("bundled default theme TOML must be valid");
        Self::apply_file_spec(Self::empty(), &spec)
            .expect("bundled default theme TOML must resolve cleanly")
    }

    fn load_builtin(toml: &str) -> Self {
        Self::from_toml(toml).expect("bundled built-in theme TOML must be valid")
    }

    /// Parses a TOML theme document, applying optional partial overrides onto a base palette.
    pub fn from_toml(input: &str) -> Result<Self> {
        let mut visited = HashSet::new();
        Self::from_toml_with_context(input, None, &mut visited)
    }

    /// Loads a TOML theme file from disk, resolving `inherits` against built-in palettes or
    /// relative / absolute theme file paths with cycle detection.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self> {
        let mut visited = HashSet::new();
        Self::load_file_inner(path.as_ref(), &mut visited)
    }

    fn load_file_inner(path: &Path, visited: &mut HashSet<PathBuf>) -> Result<Self> {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !visited.insert(canonical.clone()) {
            bail!(
                "theme inheritance cycle detected at `{}`",
                canonical.display()
            );
        }
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read theme file `{}`", path.display()))?;
        let base_dir = path.parent();
        let result = Self::from_toml_with_context(&content, base_dir, visited);
        visited.remove(&canonical);
        result
    }

    fn from_toml_with_context(
        input: &str,
        base_dir: Option<&Path>,
        visited: &mut HashSet<PathBuf>,
    ) -> Result<Self> {
        let spec: ThemeFile = toml::from_str(input).context("failed to parse theme TOML")?;
        Self::from_file_spec(&spec, base_dir, visited)
    }

    fn from_file_spec(
        spec: &ThemeFile,
        base_dir: Option<&Path>,
        visited: &mut HashSet<PathBuf>,
    ) -> Result<Self> {
        if spec.inherits.is_some() && spec.base.is_some() {
            bail!("theme file cannot set both `inherits` and `base`");
        }

        let base = if let Some(parent) = spec.inherits.as_deref() {
            if let Some(builtin) = Self::by_name(parent) {
                builtin
            } else {
                let parent_path = Path::new(parent);
                let resolved = if parent_path.is_absolute() {
                    parent_path.to_path_buf()
                } else if let Some(dir) = base_dir {
                    dir.join(parent_path)
                } else {
                    parent_path.to_path_buf()
                };
                if !resolved.exists() {
                    bail!("unknown inherited theme `{parent}`");
                }
                Self::load_file_inner(&resolved, visited)?
            }
        } else if let Some(name) = spec.base.as_deref() {
            Self::by_name(name).ok_or_else(|| anyhow!("unknown base theme `{name}`"))?
        } else {
            Self::default()
        };
        Self::apply_file_spec(base, spec)
    }

    fn apply_file_spec(mut theme: Self, spec: &ThemeFile) -> Result<Self> {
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
        apply_optional_style(&mut theme.md_table_border, spec.md_table_border.as_ref())?;
        apply_optional_style(&mut theme.md_table_header, spec.md_table_header.as_ref())?;
        apply_optional_style(&mut theme.md_code_keyword, spec.md_code_keyword.as_ref())?;
        apply_optional_style(&mut theme.md_code_string, spec.md_code_string.as_ref())?;
        apply_optional_style(&mut theme.md_code_comment, spec.md_code_comment.as_ref())?;
        apply_optional_style(&mut theme.md_code_number, spec.md_code_number.as_ref())?;
        apply_optional_style(&mut theme.md_code_type, spec.md_code_type.as_ref())?;
        apply_optional_style(&mut theme.overlay_title, spec.overlay_title.as_ref())?;
        apply_optional_style(&mut theme.overlay_selected, spec.overlay_selected.as_ref())?;
        apply_optional_style(&mut theme.overlay_item, spec.overlay_item.as_ref())?;
        apply_optional_style(&mut theme.status_bar, spec.status_bar.as_ref())?;

        if let Some(tui_patch) = &spec.tui {
            match &mut theme.tui {
                Some(existing) => existing.merge(tui_patch.clone()),
                None => theme.tui = Some(tui_patch.clone()),
            }
        }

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
    /// Optional parent theme name (`default`, `catppuccin-mocha`, `catppuccin-latte`) or file path
    /// inherited for both colors and `[tui]` defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherits: Option<String>,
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
    /// Markdown table border style override.
    pub md_table_border: Option<StyleSpec>,
    /// Markdown table header style override.
    pub md_table_header: Option<StyleSpec>,
    /// Syntax-highlighted code keyword style override.
    pub md_code_keyword: Option<StyleSpec>,
    /// Syntax-highlighted code string style override.
    pub md_code_string: Option<StyleSpec>,
    /// Syntax-highlighted code comment style override.
    pub md_code_comment: Option<StyleSpec>,
    /// Syntax-highlighted code number style override.
    pub md_code_number: Option<StyleSpec>,
    /// Syntax-highlighted code type style override.
    pub md_code_type: Option<StyleSpec>,
    /// Overlay title style override.
    pub overlay_title: Option<StyleSpec>,
    /// Highlighted overlay item style override.
    pub overlay_selected: Option<StyleSpec>,
    /// Unselected overlay item style override.
    pub overlay_item: Option<StyleSpec>,
    /// Status bar style override.
    pub status_bar: Option<StyleSpec>,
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
        assert_eq!(theme.user_body.fg, Some(Color::Reset));
        assert_eq!(theme.assistant_prefix.fg, Some(Color::Green));
        assert_eq!(theme.tool_error.fg, Some(Color::Red));
        assert_eq!(theme.status_bar.bg, None);
        assert!(theme.muted.add_modifier.contains(Modifier::DIM));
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

        let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");
        let latte = Theme::by_name("Catppuccin-Latte").expect("catppuccin-latte should load");

        assert_eq!(mocha.border_focused.fg, Some(Color::Rgb(0xb4, 0xbe, 0xfe)));
        assert_eq!(mocha.status_bar.bg, Some(Color::Rgb(0x31, 0x32, 0x44)));
        assert_eq!(latte.border_focused.fg, Some(Color::Rgb(0x72, 0x87, 0xfd)));
        assert_eq!(latte.status_bar.bg, Some(Color::Rgb(0xcc, 0xd0, 0xda)));
        assert_ne!(mocha, latte);
        assert_eq!(Theme::by_name("unknown-palette"), None);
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
        let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");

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
        let latte = Theme::by_name("catppuccin-latte").expect("catppuccin-latte should load");
        assert_eq!(theme.md_blockquote.fg, Some(Color::Rgb(0x12, 0x34, 0x56)));
        assert!(theme.md_blockquote.add_modifier.contains(Modifier::DIM));
        assert_eq!(theme.border, latte.border);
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

    #[test]
    fn from_toml_parses_theme_tui_defaults_and_user_overrides_win() {
        let theme_toml = indoc! {r#"
            base = "catppuccin-mocha"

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
        let user_patch: crate::config::TuiConfigPatch =
            toml::from_str(user_toml).expect("user tui patch should parse");
        let resolved = crate::config::resolve_tui_config(theme.tui_overrides(), None, &user_patch);

        assert!(theme.tui_overrides().is_some());
        assert_eq!(
            resolved.layout.slots,
            vec![
                crate::config::LayoutSlot::Header,
                crate::config::LayoutSlot::Transcript,
                crate::config::LayoutSlot::Input,
                crate::config::LayoutSlot::Statusline,
                crate::config::LayoutSlot::Hints,
            ]
        );
        assert_eq!(resolved.layout.padding_x, 2);
        assert_eq!(resolved.input.border, crate::config::InputBorderStyle::None);
        assert_eq!(resolved.input.prompt, "» ");
        assert_eq!(
            resolved.chrome.message_style,
            crate::config::MessageStyle::Box
        );
        assert_eq!(resolved.chrome.tool_style, crate::config::ToolStyle::Card);
        assert_eq!(resolved.chrome.density, crate::config::Density::Compact);
        assert!(!resolved.chrome.show_dividers);
    }

    #[test]
    fn default_theme_defers_tui_defaults_to_tui_preset() {
        assert!(Theme::default().tui_overrides().is_none());
    }

    #[test]
    fn inherits_supports_builtin_and_file_paths_and_detects_cycles() {
        let partial = indoc! {r##"
            inherits = "default"

            [user_prefix]
            fg = "#00ffaa"

            [tui.input]
            border = "rounded"
        "##};
        let theme = Theme::from_toml(partial).expect("inherits default should parse");
        assert_eq!(theme.user_prefix.fg, Some(Color::Rgb(0x00, 0xff, 0xaa)));
        let resolved = theme
            .tui_overrides()
            .expect("inherited [tui] should be present")
            .resolve();
        assert_eq!(
            resolved.input.border,
            crate::config::InputBorderStyle::Rounded
        );
        assert_eq!(resolved.chrome.density, crate::config::Density::Normal);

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
        let child_tui = child
            .tui_overrides()
            .expect("child should inherit [tui]")
            .resolve();
        assert_eq!(child_tui.chrome.density, crate::config::Density::Relaxed);
        assert_eq!(
            child_tui.input.border,
            crate::config::InputBorderStyle::None
        );

        let cycle_a = dir.path().join("a.toml");
        let cycle_b = dir.path().join("b.toml");
        std::fs::write(&cycle_a, "inherits = \"b.toml\"\n").expect("write a.toml");
        std::fs::write(&cycle_b, "inherits = \"a.toml\"\n").expect("write b.toml");

        let err = Theme::load_file(&cycle_a).expect_err("inheritance cycle must fail");
        assert!(err.to_string().contains("cycle"));
    }

    #[test]
    fn builtin_palettes_define_table_and_syntax_highlight_tokens() {
        for name in Theme::builtin_names() {
            let theme = Theme::by_name(name).expect("built-in palette should load");
            let tokens = [
                ("md_table_border", theme.md_table_border),
                ("md_table_header", theme.md_table_header),
                ("md_code_keyword", theme.md_code_keyword),
                ("md_code_string", theme.md_code_string),
                ("md_code_comment", theme.md_code_comment),
                ("md_code_number", theme.md_code_number),
                ("md_code_type", theme.md_code_type),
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
            base = "catppuccin-mocha"

            [md_table_border]
            fg = "#112233"

            [md_code_keyword]
            fg = "#abcdef"
            bold = true
        "##};

        let theme = Theme::from_toml(toml).expect("partial override TOML should parse");
        let base = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");

        assert_eq!(theme.md_table_border.fg, Some(Color::Rgb(0x11, 0x22, 0x33)));
        assert_eq!(theme.md_code_keyword.fg, Some(Color::Rgb(0xab, 0xcd, 0xef)));
        assert!(theme.md_code_keyword.add_modifier.contains(Modifier::BOLD));

        assert_eq!(theme.md_table_header, base.md_table_header);
        assert_eq!(theme.md_code_string, base.md_code_string);
        assert_eq!(theme.md_code_comment, base.md_code_comment);
        assert_eq!(theme.md_code_number, base.md_code_number);
        assert_eq!(theme.md_code_type, base.md_code_type);
    }
}
