//! Shared plugin rendering context, theme serialization, ANSI palette, and ANSI line parsing.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::Theme;

/// Serializable style slot passed to plugins in render and statusline contexts.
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

    /// Renders this style as an ANSI SGR escape sequence prefix (or empty string when default).
    #[must_use]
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

/// Semantic theme slots serialized to plugins inside [`RenderContextInput`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginThemeInput {
    /// Primary body foreground style.
    pub fg: ThemeStyle,
    /// Muted / secondary metadata style.
    pub muted: ThemeStyle,
    /// Neutral border and divider style.
    pub border: ThemeStyle,
    /// Focused border / subtle accent style.
    pub border_focused: ThemeStyle,
    /// Highlighted / active selection style.
    pub selected: ThemeStyle,
    /// View title and prominent KPI value style.
    pub title: ThemeStyle,
    /// Section heading style.
    pub heading: ThemeStyle,
    /// Accent / highlight bar style.
    pub accent: ThemeStyle,
    /// Link / secondary accent style.
    pub link: ThemeStyle,
    /// Table header row style.
    pub table_header: ThemeStyle,
    /// Table horizontal rule border style.
    pub table_border: ThemeStyle,
    /// Healthy / success semantic style.
    pub ok: ThemeStyle,
    /// Caution / warning semantic style.
    pub warn: ThemeStyle,
    /// Error / critical semantic style.
    pub error: ThemeStyle,
    /// Informational notice semantic style.
    pub info: ThemeStyle,
}

impl PluginThemeInput {
    /// Builds a [`PluginThemeInput`] from the active TUI [`Theme`].
    #[must_use]
    pub fn from_theme(theme: &Theme) -> Self {
        Self {
            fg: ThemeStyle::from_style(theme.overlay.item),
            muted: ThemeStyle::from_style(theme.chrome.muted),
            border: ThemeStyle::from_style(theme.chrome.border),
            border_focused: ThemeStyle::from_style(theme.chrome.border_focused),
            selected: ThemeStyle::from_style(theme.overlay.selected),
            title: ThemeStyle::from_style(theme.overlay.title),
            heading: ThemeStyle::from_style(theme.markdown.heading),
            accent: ThemeStyle::from_style(theme.markdown.inline_code),
            link: ThemeStyle::from_style(theme.markdown.link),
            table_header: ThemeStyle::from_style(theme.markdown.table_header),
            table_border: ThemeStyle::from_style(theme.markdown.table_border),
            ok: ThemeStyle::from_style(theme.tool.ok),
            warn: ThemeStyle::from_style(theme.tool.running),
            error: ThemeStyle::from_style(theme.tool.error),
            info: ThemeStyle::from_style(theme.message.system),
        }
    }
}

/// Pre-rendered ANSI SGR prefixes corresponding to [`PluginThemeInput`] slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    #[must_use]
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
pub struct RenderContextInput {
    /// Available body width in display columns (excluding shell horizontal padding).
    pub width: u16,
    /// Available body height in display rows (excluding shell header/dividers/footer).
    pub height: u16,
    /// Glyph capabilities and separator string.
    pub glyphs: GlyphsInput,
    /// Semantic theme palette.
    pub theme: PluginThemeInput,
    /// Pre-rendered ANSI SGR prefixes for zero-dependency script plugins.
    pub ansi: AnsiPalette,
}

impl RenderContextInput {
    /// Builds a [`RenderContextInput`] from `app` and the available body viewport dimensions.
    #[must_use]
    pub fn from_app(app: &App, body_width: u16, body_height: u16) -> Self {
        let theme = PluginThemeInput::from_theme(app.theme());
        let ansi = AnsiPalette::from_theme_input(&theme);
        Self {
            width: body_width,
            height: body_height,
            glyphs: GlyphsInput::from_glyphs(&app.tui_config().glyphs),
            theme,
            ansi,
        }
    }
}

/// Horizontal padding in columns on each side of the plugin view body.
pub(crate) const PLUGIN_VIEW_BODY_PAD_X: u16 = 1;

/// Computes the inner body `(width, height)` available to a plugin view inside a terminal viewport.
#[must_use]
pub const fn plugin_view_body_size(terminal_size: (u16, u16)) -> (u16, u16) {
    let (term_w, term_h) = terminal_size;
    let pad = if term_w / 2 < PLUGIN_VIEW_BODY_PAD_X {
        term_w / 2
    } else {
        PLUGIN_VIEW_BODY_PAD_X
    };
    let body_w = term_w.saturating_sub(pad * 2);
    let content_h = term_h.saturating_sub(1);
    let body_h = if content_h >= 4 {
        content_h - 3
    } else if content_h > 1 {
        content_h - 1
    } else {
        1
    };
    (body_w, body_h)
}

/// Parses a single ANSI SGR-styled line into a Ratatui [`Line`].
///
/// Falls back to raw text if ANSI parsing fails.
#[must_use]
pub fn parse_single_ansi_line(line: &str) -> Line<'static> {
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
mod tests {
    use ox_core::test_support::TEST_MODEL;
    use ratatui::style::{Color, Modifier, Style};

    use super::*;
    use crate::app::App;

    #[test]
    fn theme_style_to_ansi_sgr_formats_rgb_named_reset_and_modifiers() {
        let rgb_bold = ThemeStyle::from_style(
            Style::default()
                .fg(Color::Rgb(137, 180, 250))
                .bg(Color::Rgb(30, 30, 46))
                .add_modifier(Modifier::BOLD | Modifier::ITALIC),
        );
        assert_eq!(
            rgb_bold.to_ansi_sgr(),
            "\x1b[1;3;38;2;137;180;250;48;2;30;30;46m"
        );

        let named = ThemeStyle::from_style(
            Style::default()
                .fg(Color::LightCyan)
                .bg(Color::Reset)
                .add_modifier(Modifier::DIM | Modifier::UNDERLINED),
        );
        assert_eq!(named.to_ansi_sgr(), "\x1b[2;4;96;49m");

        let default_style = ThemeStyle::default();
        assert_eq!(default_style.to_ansi_sgr(), "");

        let non_ascii_hex = ThemeStyle {
            fg: Some("#a\u{00e9}a\u{00e9}".to_owned()),
            ..ThemeStyle::default()
        };
        assert_eq!(non_ascii_hex.to_ansi_sgr(), "");
    }

    #[test]
    fn render_context_from_app_populates_dimensions_theme_and_ansi_palette() {
        let app = App::new(TEST_MODEL);
        let ctx = RenderContextInput::from_app(&app, 102, 22);
        assert_eq!(ctx.width, 102);
        assert_eq!(ctx.height, 22);
        assert_eq!(ctx.ansi.reset, "\x1b[0m");
        assert_eq!(ctx.ansi.bold, "\x1b[1m");
        assert_eq!(ctx.ansi.dim, "\x1b[2m");
        assert_eq!(ctx.ansi.title, ctx.theme.title.to_ansi_sgr());
        assert_eq!(ctx.ansi.ok, ctx.theme.ok.to_ansi_sgr());
    }
}
