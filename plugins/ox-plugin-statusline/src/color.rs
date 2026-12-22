//! Standalone ANSI color, style, WCAG contrast, SGR parsing, and SGR emission helpers.

mod ansi;

pub use anstyle::{AnsiColor, Color, Effects, RgbColor};
use unicode_width::UnicodeWidthStr as _;

pub use self::ansi::{parse_ansi_spans, render_ansi_line, sanitize_plain_text};
use crate::protocol::ThemeStyle;

const DARK_CONTRAST_FG: Color = rgb(0x1e, 0x1e, 0x2e);
const LIGHT_CONTRAST_FG: Color = rgb(0xef, 0xf1, 0xf5);

/// Constructs a 24-bit RGB [`Color`].
pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(RgbColor(r, g, b))
}

/// Terminal text style with optional foreground, background, and additive / subtractive effects.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    /// Foreground color.
    pub fg: Option<Color>,
    /// Background color.
    pub bg: Option<Color>,
    /// Effects enabled by this style.
    pub add_effects: Effects,
    /// Effects explicitly disabled when patching over another style.
    pub sub_effects: Effects,
}

impl Style {
    /// Returns an empty default style.
    pub const fn new() -> Self {
        Self {
            fg: None,
            bg: None,
            add_effects: Effects::new(),
            sub_effects: Effects::new(),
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

    /// Returns a copy with `effect` added.
    #[must_use]
    pub const fn add_effect(mut self, effect: Effects) -> Self {
        self.sub_effects = self.sub_effects.remove(effect);
        self.add_effects = self.add_effects.insert(effect);
        self
    }

    /// Returns a copy with `effect` explicitly removed.
    #[must_use]
    pub const fn remove_effect(mut self, effect: Effects) -> Self {
        self.add_effects = self.add_effects.remove(effect);
        self.sub_effects = self.sub_effects.insert(effect);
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
        self.add_effects = self
            .add_effects
            .remove(other.sub_effects)
            .insert(other.add_effects);
        self.sub_effects = self
            .sub_effects
            .remove(other.add_effects)
            .insert(other.sub_effects);
        self
    }

    /// Converts the active foreground, background, and effects into an [`anstyle::Style`].
    pub const fn to_anstyle(self) -> anstyle::Style {
        anstyle::Style::new()
            .fg_color(self.fg)
            .bg_color(self.bg)
            .effects(self.add_effects)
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
    #[cfg(test)]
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
        return Some(rgb(r, g, b));
    }

    let ansi = match trimmed.to_ascii_lowercase().as_str() {
        "black" => AnsiColor::Black,
        "red" => AnsiColor::Red,
        "green" => AnsiColor::Green,
        "yellow" => AnsiColor::Yellow,
        "blue" => AnsiColor::Blue,
        "magenta" => AnsiColor::Magenta,
        "cyan" => AnsiColor::Cyan,
        "gray" | "grey" => AnsiColor::White,
        "dark_gray" | "dark-gray" | "darkgray" => AnsiColor::BrightBlack,
        "light_red" | "light-red" => AnsiColor::BrightRed,
        "light_green" | "light-green" => AnsiColor::BrightGreen,
        "light_yellow" | "light-yellow" => AnsiColor::BrightYellow,
        "light_blue" | "light-blue" => AnsiColor::BrightBlue,
        "light_magenta" | "light-magenta" => AnsiColor::BrightMagenta,
        "light_cyan" | "light-cyan" => AnsiColor::BrightCyan,
        "white" => AnsiColor::BrightWhite,
        _ => return None,
    };
    Some(Color::Ansi(ansi))
}

/// Resolves a [`ThemeStyle`] into a [`Style`], ignoring unrecognized color strings.
pub fn resolve_theme_style(spec: &ThemeStyle) -> Style {
    let mut style = Style::default();
    if let Some(color) = spec.fg.as_deref().and_then(parse_color) {
        style = style.fg(color);
    }
    if let Some(color) = spec.bg.as_deref().and_then(parse_color) {
        style = style.bg(color);
    }
    for (effect, enabled) in [
        (Effects::BOLD, spec.bold),
        (Effects::DIMMED, spec.dim),
        (Effects::ITALIC, spec.italic),
        (Effects::UNDERLINE, spec.underlined),
    ] {
        style = match enabled {
            Some(true) => style.add_effect(effect),
            Some(false) => style.remove_effect(effect),
            None => style,
        };
    }
    style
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
        Color::Rgb(RgbColor(r, g, b)) => {
            let needs_dark = relative_luminance(r, g, b) > 0.35;
            if let Some(pref @ Color::Rgb(RgbColor(pr, pg, pb))) = preferred {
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
        Color::Ansi(
            AnsiColor::Black
            | AnsiColor::Blue
            | AnsiColor::Red
            | AnsiColor::Magenta
            | AnsiColor::BrightBlack,
        ) => Color::Ansi(AnsiColor::BrightWhite),
        _ => Color::Ansi(AnsiColor::Black),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AnsiColor, Color, DARK_CONTRAST_FG, LIGHT_CONTRAST_FG, contrast_fg_for, parse_color, rgb,
    };

    #[test]
    fn parse_color_supports_hex_and_named_ansi_colors() {
        let cases = [
            ("#b4befe", Some(rgb(0xb4, 0xbe, 0xfe))),
            ("  #1E1E2E ", Some(rgb(0x1e, 0x1e, 0x2e))),
            ("yellow", Some(Color::Ansi(AnsiColor::Yellow))),
            ("dark-gray", Some(Color::Ansi(AnsiColor::BrightBlack))),
            ("light_blue", Some(Color::Ansi(AnsiColor::BrightBlue))),
            ("reset", None),
            ("#12345", None),
            ("chartreuse", None),
        ];

        for (raw, expected) in cases {
            assert_eq!(parse_color(raw), expected, "raw `{raw}`");
        }
    }

    #[test]
    fn contrast_fg_for_picks_dark_on_light_and_light_on_dark() {
        let preferred_dark = rgb(0x11, 0x11, 0x1b);
        let preferred_light = rgb(0xf5, 0xf5, 0xf5);

        let cases = [
            ("light_rgb", rgb(0xf9, 0xe2, 0xaf), None, DARK_CONTRAST_FG),
            ("dark_rgb", rgb(0x1e, 0x1e, 0x2e), None, LIGHT_CONTRAST_FG),
            (
                "matching_preferred_dark",
                rgb(0xb4, 0xbe, 0xfe),
                Some(preferred_dark),
                preferred_dark,
            ),
            (
                "wrong_polarity_light_preferred_on_light_bg",
                rgb(0xb4, 0xbe, 0xfe),
                Some(preferred_light),
                DARK_CONTRAST_FG,
            ),
            (
                "wrong_polarity_dark_preferred_on_dark_bg",
                rgb(0x1e, 0x1e, 0x2e),
                Some(preferred_dark),
                LIGHT_CONTRAST_FG,
            ),
            (
                "ansi_dark",
                Color::Ansi(AnsiColor::Blue),
                None,
                Color::Ansi(AnsiColor::BrightWhite),
            ),
            (
                "ansi_light",
                Color::Ansi(AnsiColor::Yellow),
                None,
                Color::Ansi(AnsiColor::Black),
            ),
        ];

        for (name, bg, preferred, expected) in cases {
            assert_eq!(contrast_fg_for(bg, preferred), expected, "case `{name}`");
        }
    }
}
