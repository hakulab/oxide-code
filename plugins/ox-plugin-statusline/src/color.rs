//! Standalone ANSI color, style, WCAG contrast, SGR parsing, and SGR emission helpers.

mod ansi;

use unicode_width::UnicodeWidthStr as _;

pub use self::ansi::{parse_ansi_spans, render_ansi_line};
use crate::config::SegmentStyle;
use crate::protocol::ThemeStyle;

const DARK_CONTRAST_FG: Color = Color::Rgb(0x1e, 0x1e, 0x2e);
const LIGHT_CONTRAST_FG: Color = Color::Rgb(0xef, 0xf1, 0xf5);

/// Terminal color value supporting ANSI 16-color, 256-color, and 24-bit RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// Terminal default color.
    Reset,
    /// Standard ANSI black (30/40).
    Black,
    /// Standard ANSI red (31/41).
    Red,
    /// Standard ANSI green (32/42).
    Green,
    /// Standard ANSI yellow (33/43).
    Yellow,
    /// Standard ANSI blue (34/44).
    Blue,
    /// Standard ANSI magenta (35/45).
    Magenta,
    /// Standard ANSI cyan (36/46).
    Cyan,
    /// Standard ANSI white / light gray (37/47).
    Gray,
    /// Bright ANSI black / dark gray (90/100).
    DarkGray,
    /// Bright ANSI red (91/101).
    LightRed,
    /// Bright ANSI green (92/102).
    LightGreen,
    /// Bright ANSI yellow (93/103).
    LightYellow,
    /// Bright ANSI blue (94/104).
    LightBlue,
    /// Bright ANSI magenta (95/105).
    LightMagenta,
    /// Bright ANSI cyan (96/106).
    LightCyan,
    /// Bright ANSI white (97/107).
    White,
    /// 256-color palette index (38;5;n / 48;5;n).
    Indexed(u8),
    /// 24-bit truecolor RGB (38;2;r;g;b / 48;2;r;g;b).
    Rgb(u8, u8, u8),
}

/// Bitmask of ANSI SGR text modifiers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Modifiers(u8);

impl Modifiers {
    /// No modifiers enabled.
    pub const NONE: Self = Self(0);
    /// Bold text (SGR 1).
    pub const BOLD: Self = Self(1 << 0);
    /// Dim / faint text (SGR 2).
    pub const DIM: Self = Self(1 << 1);
    /// Italic text (SGR 3).
    pub const ITALIC: Self = Self(1 << 2);
    /// Underlined text (SGR 4).
    pub const UNDERLINED: Self = Self(1 << 3);
    /// Reversed foreground and background (SGR 7).
    pub const REVERSED: Self = Self(1 << 4);
    /// Crossed-out text (SGR 9).
    pub const CROSSED_OUT: Self = Self(1 << 5);

    /// Returns `true` when no modifier bits are set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when all bits in `other` are set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Sets all bits from `other` in `self`.
    pub const fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Clears all bits from `other` in `self`.
    pub const fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

/// Terminal text style with optional foreground, background, and additive / subtractive modifiers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    /// Foreground color.
    pub fg: Option<Color>,
    /// Background color.
    pub bg: Option<Color>,
    /// Modifiers enabled by this style.
    pub add_modifier: Modifiers,
    /// Modifiers explicitly disabled when patching over another style.
    pub sub_modifier: Modifiers,
}

impl Style {
    /// Returns an empty default style.
    pub const fn new() -> Self {
        Self {
            fg: None,
            bg: None,
            add_modifier: Modifiers::NONE,
            sub_modifier: Modifiers::NONE,
        }
    }

    /// Returns a copy with `fg` set.
    #[must_use]
    pub const fn fg(mut self, color: Color) -> Self {
        self.fg = Some(color);
        self
    }

    /// Returns a copy with `bg` set.
    #[must_use]
    pub const fn bg(mut self, color: Color) -> Self {
        self.bg = Some(color);
        self
    }

    /// Returns a copy with `modifier` added.
    #[must_use]
    pub const fn add_modifier(mut self, modifier: Modifiers) -> Self {
        self.sub_modifier.remove(modifier);
        self.add_modifier.insert(modifier);
        self
    }

    /// Returns a copy with `modifier` explicitly removed.
    #[must_use]
    pub const fn remove_modifier(mut self, modifier: Modifiers) -> Self {
        self.add_modifier.remove(modifier);
        self.sub_modifier.insert(modifier);
        self
    }

    /// Merges `other` over `self`, preserving unset fields from `self`.
    #[must_use]
    pub const fn patch(mut self, other: Self) -> Self {
        if other.fg.is_some() {
            self.fg = other.fg;
        }
        if other.bg.is_some() {
            self.bg = other.bg;
        }
        self.add_modifier.remove(other.sub_modifier);
        self.add_modifier.insert(other.add_modifier);
        self.sub_modifier.remove(other.add_modifier);
        self.sub_modifier.insert(other.sub_modifier);
        self
    }

    /// Returns `true` when no foreground, background, or active modifiers are set.
    pub const fn is_plain(self) -> bool {
        self.fg.is_none() && self.bg.is_none() && self.add_modifier.is_empty()
    }
}

/// Text span paired with its resolved [`Style`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSpan {
    /// Plain display text without escape sequences.
    pub text: String,
    /// Style applied to `text`.
    pub style: Style,
}

impl StyledSpan {
    /// Constructs a styled span.
    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }

    /// Constructs an unstyled span.
    pub fn raw(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: Style::default(),
        }
    }

    /// Returns the display column width of this span.
    pub fn width(&self) -> usize {
        self.text.width()
    }
}

/// Parses a `#RRGGBB` hex string or named ANSI color.
pub fn parse_color(raw: &str) -> Option<Color> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() != 6 || !hex.is_ascii() {
            return None;
        }
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(Color::Rgb(r, g, b));
    }

    match trimmed.to_ascii_lowercase().as_str() {
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "dark-gray" | "darkgray" => Some(Color::DarkGray),
        "light_red" | "light-red" => Some(Color::LightRed),
        "light_green" | "light-green" => Some(Color::LightGreen),
        "light_yellow" | "light-yellow" => Some(Color::LightYellow),
        "light_blue" | "light-blue" => Some(Color::LightBlue),
        "light_magenta" | "light-magenta" => Some(Color::LightMagenta),
        "light_cyan" | "light-cyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        "reset" => Some(Color::Reset),
        _ => None,
    }
}

/// Resolves a [`SegmentStyle`] into a [`Style`], ignoring unrecognized color strings.
pub fn resolve_segment_style(spec: &SegmentStyle) -> Style {
    resolve_style_fields(
        spec.fg.as_deref(),
        spec.bg.as_deref(),
        spec.bold,
        spec.dim,
        spec.italic,
        spec.underlined,
    )
}

/// Resolves a [`ThemeStyle`] into a [`Style`], ignoring unrecognized color strings.
pub fn resolve_theme_style(spec: &ThemeStyle) -> Style {
    resolve_style_fields(
        spec.fg.as_deref(),
        spec.bg.as_deref(),
        spec.bold,
        spec.dim,
        spec.italic,
        spec.underlined,
    )
}

fn resolve_style_fields(
    fg: Option<&str>,
    bg: Option<&str>,
    bold: Option<bool>,
    dim: Option<bool>,
    italic: Option<bool>,
    underlined: Option<bool>,
) -> Style {
    let mut style = Style::default();
    if let Some(color) = fg.and_then(parse_color) {
        style = style.fg(color);
    }
    if let Some(color) = bg.and_then(parse_color) {
        style = style.bg(color);
    }
    style = apply_modifier(style, Modifiers::BOLD, bold);
    style = apply_modifier(style, Modifiers::DIM, dim);
    style = apply_modifier(style, Modifiers::ITALIC, italic);
    style = apply_modifier(style, Modifiers::UNDERLINED, underlined);
    style
}

const fn apply_modifier(style: Style, modifier: Modifiers, enabled: Option<bool>) -> Style {
    match enabled {
        Some(true) => style.add_modifier(modifier),
        Some(false) => style.remove_modifier(modifier),
        None => style,
    }
}

/// Computes WCAG 2.x relative luminance in `[0.0, 1.0]` for an sRGB triple.
pub fn relative_luminance(r: u8, g: u8, b: u8) -> f64 {
    fn linearize(channel: u8) -> f64 {
        let s = f64::from(channel) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linearize(r) + 0.7152 * linearize(g) + 0.0722 * linearize(b)
}

/// Selects a readable foreground color for `bg`, keeping `preferred` when its polarity matches.
pub fn contrast_fg_for(bg: Color, preferred: Option<Color>) -> Color {
    match bg {
        Color::Rgb(r, g, b) => {
            let needs_dark = relative_luminance(r, g, b) > 0.35;
            if let Some(pref @ Color::Rgb(pr, pg, pb)) = preferred {
                let pref_is_dark = relative_luminance(pr, pg, pb) <= 0.179;
                if pref_is_dark == needs_dark {
                    return pref;
                }
            }
            if needs_dark {
                DARK_CONTRAST_FG
            } else {
                LIGHT_CONTRAST_FG
            }
        }
        Color::Black | Color::Blue | Color::Red | Color::Magenta | Color::DarkGray => Color::White,
        _ => Color::Black,
    }
}

#[cfg(test)]
mod tests {
    use super::{Color, DARK_CONTRAST_FG, LIGHT_CONTRAST_FG, contrast_fg_for, parse_color};

    #[test]
    fn parse_color_supports_hex_and_named_ansi_colors() {
        let cases = [
            ("#b4befe", Some(Color::Rgb(0xb4, 0xbe, 0xfe))),
            ("  #1E1E2E ", Some(Color::Rgb(0x1e, 0x1e, 0x2e))),
            ("yellow", Some(Color::Yellow)),
            ("dark-gray", Some(Color::DarkGray)),
            ("light_blue", Some(Color::LightBlue)),
            ("reset", Some(Color::Reset)),
            ("#12345", None),
            ("chartreuse", None),
        ];

        for (raw, expected) in cases {
            assert_eq!(parse_color(raw), expected, "raw `{raw}`");
        }
    }

    #[test]
    fn contrast_fg_for_picks_dark_on_light_and_light_on_dark() {
        let preferred_dark = Color::Rgb(0x11, 0x11, 0x1b);
        let preferred_light = Color::Rgb(0xf5, 0xf5, 0xf5);

        let cases = [
            (
                "light_rgb",
                Color::Rgb(0xf9, 0xe2, 0xaf),
                None,
                DARK_CONTRAST_FG,
            ),
            (
                "dark_rgb",
                Color::Rgb(0x1e, 0x1e, 0x2e),
                None,
                LIGHT_CONTRAST_FG,
            ),
            (
                "matching_preferred_dark",
                Color::Rgb(0xb4, 0xbe, 0xfe),
                Some(preferred_dark),
                preferred_dark,
            ),
            (
                "wrong_polarity_light_preferred_on_light_bg",
                Color::Rgb(0xb4, 0xbe, 0xfe),
                Some(preferred_light),
                DARK_CONTRAST_FG,
            ),
            (
                "wrong_polarity_dark_preferred_on_dark_bg",
                Color::Rgb(0x1e, 0x1e, 0x2e),
                Some(preferred_dark),
                LIGHT_CONTRAST_FG,
            ),
            ("ansi_dark", Color::Blue, None, Color::White),
            ("ansi_light", Color::Yellow, None, Color::Black),
        ];

        for (name, bg, preferred, expected) in cases {
            assert_eq!(contrast_fg_for(bg, preferred), expected, "case `{name}`");
        }
    }
}
