//! Lightweight ANSI SGR styling, theme parsing, and Unicode display-width text helpers.

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::Value;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

/// Standard ANSI-16 named terminal color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedColor {
    /// Black (30 / 40).
    Black,
    /// Red (31 / 41).
    Red,
    /// Green (32 / 42).
    Green,
    /// Yellow (33 / 43).
    Yellow,
    /// Blue (34 / 44).
    Blue,
    /// Magenta (35 / 45).
    Magenta,
    /// Cyan (36 / 46).
    Cyan,
    /// Gray / white (37 / 47).
    Gray,
    /// Bright black / dark gray (90 / 100).
    DarkGray,
    /// Bright red (91 / 101).
    LightRed,
    /// Bright green (92 / 102).
    LightGreen,
    /// Bright yellow (93 / 103).
    LightYellow,
    /// Bright blue (94 / 104).
    LightBlue,
    /// Bright magenta (95 / 105).
    LightMagenta,
    /// Bright cyan (96 / 106).
    LightCyan,
    /// Bright white (97 / 107).
    White,
}

impl NamedColor {
    const fn sgr_code(self, is_bg: bool) -> u8 {
        let base = match self {
            Self::Black => 30,
            Self::Red => 31,
            Self::Green => 32,
            Self::Yellow => 33,
            Self::Blue => 34,
            Self::Magenta => 35,
            Self::Cyan => 36,
            Self::Gray => 37,
            Self::DarkGray => 90,
            Self::LightRed => 91,
            Self::LightGreen => 92,
            Self::LightYellow => 93,
            Self::LightBlue => 94,
            Self::LightMagenta => 95,
            Self::LightCyan => 96,
            Self::White => 97,
        };
        if is_bg { base + 10 } else { base }
    }
}

/// Terminal color value emitted as ANSI SGR codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// 24-bit truecolor RGB.
    Rgb(u8, u8, u8),
    /// Standard ANSI-16 named color.
    Named(NamedColor),
    /// Terminal default foreground or background (`39` / `49`).
    Reset,
}

impl Color {
    /// Parses `#RRGGBB` hex or an ANSI color name from a host theme slot.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(hex) = raw.strip_prefix('#')
            && hex.len() == 6
            && hex.is_ascii()
        {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(Self::Rgb(r, g, b));
        }

        let named = match raw {
            "black" => NamedColor::Black,
            "red" => NamedColor::Red,
            "green" => NamedColor::Green,
            "yellow" => NamedColor::Yellow,
            "blue" => NamedColor::Blue,
            "magenta" => NamedColor::Magenta,
            "cyan" => NamedColor::Cyan,
            "gray" => NamedColor::Gray,
            "dark_gray" => NamedColor::DarkGray,
            "light_red" => NamedColor::LightRed,
            "light_green" => NamedColor::LightGreen,
            "light_yellow" => NamedColor::LightYellow,
            "light_blue" => NamedColor::LightBlue,
            "light_magenta" => NamedColor::LightMagenta,
            "light_cyan" => NamedColor::LightCyan,
            "white" => NamedColor::White,
            "reset" => return Some(Self::Reset),
            _ => return None,
        };
        Some(Self::Named(named))
    }

    fn push_sgr(self, is_bg: bool, out: &mut String, has_prev: &mut bool) {
        if *has_prev {
            out.push(';');
        }
        *has_prev = true;
        match self {
            Self::Rgb(r, g, b) => {
                let prefix = if is_bg { 48 } else { 38 };
                _ = write!(out, "{prefix};2;{r};{g};{b}");
            }
            Self::Named(named) => {
                _ = write!(out, "{}", named.sgr_code(is_bg));
            }
            Self::Reset => {
                out.push_str(if is_bg { "49" } else { "39" });
            }
        }
    }
}

/// Bitmask of ANSI SGR text attribute modifiers for a [`Style`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Modifiers(u8);

impl Modifiers {
    /// Empty modifier set.
    pub const NONE: Self = Self(0);
    /// Bold / bright intensity (`1`).
    pub const BOLD: u8 = 1 << 0;
    /// Dim / faint intensity (`2`).
    pub const DIM: u8 = 1 << 1;
    /// Italic (`3`).
    pub const ITALIC: u8 = 1 << 2;
    /// Underlined (`4`).
    pub const UNDERLINED: u8 = 1 << 3;

    /// Returns `true` when no modifier bit is set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when all bits in `flag` are set.
    #[must_use]
    pub const fn contains(self, flag: u8) -> bool {
        self.0 & flag == flag
    }

    /// Returns a copy with `flag` set.
    #[must_use]
    pub const fn with(self, flag: u8) -> Self {
        Self(self.0 | flag)
    }

    /// Returns a copy with `flag` cleared.
    #[must_use]
    pub const fn without(self, flag: u8) -> Self {
        Self(self.0 & !flag)
    }
}

/// Lightweight ANSI style combining optional foreground, background, and modifiers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    /// Foreground color.
    pub fg: Option<Color>,
    /// Background color.
    pub bg: Option<Color>,
    /// Text modifiers.
    pub modifiers: Modifiers,
}

impl Style {
    /// Creates a style with only a foreground RGB color.
    #[must_use]
    pub const fn fg_rgb(r: u8, g: u8, b: u8) -> Self {
        Self {
            fg: Some(Color::Rgb(r, g, b)),
            bg: None,
            modifiers: Modifiers::NONE,
        }
    }

    /// Returns a copy of this style with bold enabled.
    #[must_use]
    pub const fn bold(mut self) -> Self {
        self.modifiers = self.modifiers.with(Modifiers::BOLD);
        self
    }

    /// Returns a copy of this style with `bg = None` and underline cleared.
    #[must_use]
    pub const fn fg_only(mut self) -> Self {
        self.bg = None;
        self.modifiers = self.modifiers.without(Modifiers::UNDERLINED);
        self
    }

    /// Returns `true` when no foreground, background, or modifier is set.
    #[must_use]
    pub const fn is_plain(self) -> bool {
        self.fg.is_none() && self.bg.is_none() && self.modifiers.is_empty()
    }

    fn write_sgr_prefix(self, out: &mut String) {
        if self.is_plain() {
            return;
        }
        out.push_str("\x1b[");
        let mut has_prev = false;
        let mut push_code = |code: &str| {
            if has_prev {
                out.push(';');
            }
            has_prev = true;
            out.push_str(code);
        };
        if self.modifiers.contains(Modifiers::BOLD) {
            push_code("1");
        }
        if self.modifiers.contains(Modifiers::DIM) {
            push_code("2");
        }
        if self.modifiers.contains(Modifiers::ITALIC) {
            push_code("3");
        }
        if self.modifiers.contains(Modifiers::UNDERLINED) {
            push_code("4");
        }
        if let Some(fg) = self.fg {
            fg.push_sgr(false, out, &mut has_prev);
        }
        if let Some(bg) = self.bg {
            bg.push_sgr(true, out, &mut has_prev);
        }
        out.push('m');
    }
}

/// Single styled text segment inside an ANSI line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSpan {
    /// Text content (must not contain newlines).
    pub text: String,
    /// Style applied to `text`.
    pub style: Style,
}

impl StyledSpan {
    /// Creates an unstyled span.
    #[must_use]
    pub fn raw(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: Style::default(),
        }
    }

    /// Creates a styled span.
    #[must_use]
    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }

    /// Returns the terminal display width of this span's text.
    #[must_use]
    pub fn width(&self) -> usize {
        self.text.width()
    }
}

/// Renders a sequence of [`StyledSpan`]s into a single ANSI SGR-encoded string.
///
/// Coalesces adjacent spans with identical styles and emits `\x1b[0m` resets only when needed.
#[must_use]
pub fn render_ansi_line(spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    let mut active = Style::default();

    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        if span.style != active {
            if !active.is_plain() {
                out.push_str("\x1b[0m");
            }
            span.style.write_sgr_prefix(&mut out);
            active = span.style;
        }
        out.push_str(&span.text);
    }

    if !active.is_plain() {
        out.push_str("\x1b[0m");
    }
    out
}

/// Semantic theme palette parsed from `context.render.theme` with Catppuccin Mocha fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderTheme {
    /// Primary body foreground.
    pub fg: Style,
    /// Muted / secondary metadata.
    pub muted: Style,
    /// Neutral border / divider.
    pub border: Style,
    /// Focused border / heatmap level 1.
    pub border_focused: Style,
    /// Title / prominent KPI values.
    pub title: Style,
    /// Section headings.
    pub heading: Style,
    /// Accent / bar chart fill.
    pub accent: Style,
    /// Link / heatmap level 2.
    pub link: Style,
    /// Table header row.
    pub table_header: Style,
    /// Table horizontal rule.
    pub table_border: Style,
    /// Healthy / success tone.
    pub ok: Style,
    /// Caution / warning tone.
    pub warn: Style,
    /// Error / critical tone.
    pub error: Style,
    /// Informational notice tone.
    pub info: Style,
}

impl Default for RenderTheme {
    fn default() -> Self {
        // Catppuccin Mocha fallback matching `crates/ox-tui/themes/catppuccin-mocha.toml`.
        Self {
            fg: Style::fg_rgb(0xcd, 0xd6, 0xf4),
            muted: Style::fg_rgb(0x6c, 0x70, 0x86),
            border: Style::fg_rgb(0x45, 0x47, 0x5a),
            border_focused: Style::fg_rgb(0xb4, 0xbe, 0xfe),
            title: Style::fg_rgb(0x89, 0xb4, 0xfa).bold(),
            heading: Style::fg_rgb(0x89, 0xb4, 0xfa).bold(),
            accent: Style::fg_rgb(0xf9, 0xe2, 0xaf),
            link: Style::fg_rgb(0x89, 0xb4, 0xfa),
            table_header: Style::fg_rgb(0x89, 0xb4, 0xfa).bold(),
            table_border: Style::fg_rgb(0x6c, 0x70, 0x86),
            ok: Style::fg_rgb(0x89, 0xb4, 0xfa),
            warn: Style::fg_rgb(0xf9, 0xe2, 0xaf),
            error: Style::fg_rgb(0xf3, 0x8b, 0xa8),
            info: Style::fg_rgb(0xcb, 0xa6, 0xf7),
        }
    }
}

/// Glyph capability flags parsed from `context.render.glyphs`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct RenderGlyphs {
    /// Whether ASCII-only fallback glyphs should be used.
    #[serde(default)]
    pub ascii: bool,
    /// Whether Nerd Font icons are active.
    #[serde(default)]
    pub nerd: bool,
}

/// Parsed host render context forwarded via `PluginCommandContext::render`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderContext {
    /// Available body width in display columns.
    pub width: u16,
    /// Available body height in display rows.
    pub height: u16,
    /// Glyph capabilities.
    pub glyphs: RenderGlyphs,
    /// Resolved semantic theme palette.
    pub theme: RenderTheme,
}

impl Default for RenderContext {
    fn default() -> Self {
        Self {
            width: 102,
            height: 24,
            glyphs: RenderGlyphs::default(),
            theme: RenderTheme::default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct WireThemeStyle {
    fg: Option<String>,
    bg: Option<String>,
    bold: Option<bool>,
    dim: Option<bool>,
    italic: Option<bool>,
    underlined: Option<bool>,
}

impl WireThemeStyle {
    fn into_style(self, fallback: Style) -> Style {
        let fg = self.fg.as_deref().and_then(Color::parse);
        let bg = self.bg.as_deref().and_then(Color::parse);
        let has_any = fg.is_some()
            || bg.is_some()
            || self.bold.is_some()
            || self.dim.is_some()
            || self.italic.is_some()
            || self.underlined.is_some();
        if !has_any {
            return fallback;
        }
        let mut modifiers = Modifiers::NONE;
        if self.bold == Some(true) {
            modifiers = modifiers.with(Modifiers::BOLD);
        }
        if self.dim == Some(true) {
            modifiers = modifiers.with(Modifiers::DIM);
        }
        if self.italic == Some(true) {
            modifiers = modifiers.with(Modifiers::ITALIC);
        }
        if self.underlined == Some(true) {
            modifiers = modifiers.with(Modifiers::UNDERLINED);
        }
        Style { fg, bg, modifiers }
    }
}

#[derive(Debug, Default, Deserialize)]
struct WireTheme {
    fg: Option<WireThemeStyle>,
    muted: Option<WireThemeStyle>,
    border: Option<WireThemeStyle>,
    border_focused: Option<WireThemeStyle>,
    title: Option<WireThemeStyle>,
    heading: Option<WireThemeStyle>,
    accent: Option<WireThemeStyle>,
    link: Option<WireThemeStyle>,
    table_header: Option<WireThemeStyle>,
    table_border: Option<WireThemeStyle>,
    ok: Option<WireThemeStyle>,
    warn: Option<WireThemeStyle>,
    error: Option<WireThemeStyle>,
    info: Option<WireThemeStyle>,
}

#[derive(Debug, Default, Deserialize)]
struct WireRenderContext {
    width: Option<u16>,
    height: Option<u16>,
    glyphs: Option<RenderGlyphs>,
    theme: Option<WireTheme>,
}

impl RenderContext {
    /// Parses a [`RenderContext`] from an optional `context.render` JSON value, falling back to
    /// sensible defaults for any missing or malformed fields.
    #[must_use]
    pub fn from_value(raw: Option<&Value>) -> Self {
        let defaults = Self::default();
        let Some(val) = raw else {
            return defaults;
        };
        let Ok(wire) = serde_json::from_value::<WireRenderContext>(val.clone()) else {
            return defaults;
        };
        let theme = match wire.theme {
            Some(wt) => {
                let d = defaults.theme;
                RenderTheme {
                    fg: wt.fg.map_or(d.fg, |s| s.into_style(d.fg)),
                    muted: wt.muted.map_or(d.muted, |s| s.into_style(d.muted)),
                    border: wt.border.map_or(d.border, |s| s.into_style(d.border)),
                    border_focused: wt
                        .border_focused
                        .map_or(d.border_focused, |s| s.into_style(d.border_focused)),
                    title: wt.title.map_or(d.title, |s| s.into_style(d.title)),
                    heading: wt.heading.map_or(d.heading, |s| s.into_style(d.heading)),
                    accent: wt.accent.map_or(d.accent, |s| s.into_style(d.accent)),
                    link: wt.link.map_or(d.link, |s| s.into_style(d.link)),
                    table_header: wt
                        .table_header
                        .map_or(d.table_header, |s| s.into_style(d.table_header)),
                    table_border: wt
                        .table_border
                        .map_or(d.table_border, |s| s.into_style(d.table_border)),
                    ok: wt.ok.map_or(d.ok, |s| s.into_style(d.ok)),
                    warn: wt.warn.map_or(d.warn, |s| s.into_style(d.warn)),
                    error: wt.error.map_or(d.error, |s| s.into_style(d.error)),
                    info: wt.info.map_or(d.info, |s| s.into_style(d.info)),
                }
            }
            None => defaults.theme,
        };
        Self {
            width: wire.width.unwrap_or(defaults.width).max(1),
            height: wire.height.unwrap_or(defaults.height).max(1),
            glyphs: wire.glyphs.unwrap_or(defaults.glyphs),
            theme,
        }
    }
}

/// Truncates `text` to fit within `max_width` terminal columns, appending an ellipsis when clipped.
#[must_use]
pub fn truncate_to_width(text: &str, max_width: usize, ascii: bool) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_owned();
    }
    let ellipsis = if ascii { "..." } else { "…" };
    let ellipsis_w = ellipsis.width();
    if max_width <= ellipsis_w {
        let mut out = String::new();
        let mut used = 0;
        for ch in text.chars() {
            let cw = ch.width().unwrap_or(0);
            if used + cw > max_width {
                break;
            }
            out.push(ch);
            used += cw;
        }
        return out;
    }

    let budget = max_width - ellipsis_w;
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > budget {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push_str(ellipsis);
    out
}

/// Left-aligns `text` inside `width` columns, truncating with an ellipsis if wider.
#[must_use]
pub fn pad_left(text: &str, width: usize, ascii: bool) -> String {
    let fitted = truncate_to_width(text, width, ascii);
    let pad = width.saturating_sub(fitted.width());
    format!("{fitted}{}", " ".repeat(pad))
}

/// Right-aligns `text` inside `width` columns, truncating with an ellipsis if wider.
#[must_use]
pub fn pad_right(text: &str, width: usize, ascii: bool) -> String {
    let fitted = truncate_to_width(text, width, ascii);
    let pad = width.saturating_sub(fitted.width());
    format!("{}{fitted}", " ".repeat(pad))
}

/// Wraps plain text on word boundaries to fit within `max_width` columns.
#[must_use]
pub fn wrap_words(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_w = 0usize;

    for word in text.split_whitespace() {
        let word_w = word.width();
        if current.is_empty() {
            current.push_str(word);
            current_w = word_w;
        } else if current_w + 1 + word_w <= max_width {
            current.push(' ');
            current.push_str(word);
            current_w += 1 + word_w;
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
            current_w = word_w;
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn render_ansi_line_coalesces_adjacent_styles_and_resets_once() {
        let blue_bold = Style::fg_rgb(137, 180, 250).bold();
        let line = render_ansi_line(&[
            StyledSpan::styled("hello ", blue_bold),
            StyledSpan::styled("world", blue_bold),
            StyledSpan::raw(" plain"),
        ]);
        assert_eq!(
            line,
            concat!("\x1b[1;38;2;137;180;250m", "hello world", "\x1b[0m plain")
        );
    }

    #[test]
    fn render_context_parses_theme_and_falls_back_on_missing_fields() {
        let ctx = RenderContext::from_value(Some(&json!({
            "width": 84,
            "height": 20,
            "glyphs": { "ascii": true, "nerd": false },
            "theme": {
                "ok": { "fg": "green", "bold": true },
                "error": { "fg": "#ff0000" },
            },
        })));
        assert_eq!(ctx.width, 84);
        assert_eq!(ctx.height, 20);
        assert!(ctx.glyphs.ascii);
        assert_eq!(ctx.theme.ok.fg, Some(Color::Named(NamedColor::Green)));
        assert!(ctx.theme.ok.modifiers.contains(Modifiers::BOLD));
        assert_eq!(ctx.theme.error.fg, Some(Color::Rgb(255, 0, 0)));
        assert_eq!(ctx.theme.title, RenderTheme::default().title);
        assert_eq!(Color::parse("#a\u{00e9}a\u{00e9}"), None);
    }

    #[test]
    fn truncate_and_pad_respect_display_width() {
        assert_eq!(truncate_to_width("abcdef", 5, true), "ab...");
        assert_eq!(truncate_to_width("abcdef", 5, false), "abcd…");
        assert_eq!(pad_left("hi", 5, false), "hi   ");
        assert_eq!(pad_right("42", 5, false), "   42");
    }
}
