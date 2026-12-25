//! Standalone ANSI color, style, WCAG contrast, SGR parsing, and SGR emission helpers.

mod ansi;

pub use anstyle::{Ansi256Color, AnsiColor, Color, Effects, RgbColor};
use ox_protocol::tui::{WireColor, parse_wire_color};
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
    reset_fg: bool,
    reset_bg: bool,
}

impl Style {
    /// Returns an empty default style.
    pub const fn new() -> Self {
        Self {
            fg: None,
            bg: None,
            add_effects: Effects::new(),
            sub_effects: Effects::new(),
            reset_fg: false,
            reset_bg: false,
        }
    }

    /// Returns a copy with `fg` set.
    #[must_use]
    pub const fn fg(mut self, color: Color) -> Self {
        self.fg = Some(color);
        self.reset_fg = false;
        self
    }

    /// Returns a copy with `bg` set.
    #[must_use]
    pub const fn bg(mut self, color: Color) -> Self {
        self.bg = Some(color);
        self.reset_bg = false;
        self
    }

    /// Returns a copy that explicitly resets foreground to the terminal default when patched.
    #[must_use]
    pub const fn reset_fg(mut self) -> Self {
        self.fg = None;
        self.reset_fg = true;
        self
    }

    /// Returns a copy that explicitly resets background to the terminal default when patched.
    #[must_use]
    pub const fn reset_bg(mut self) -> Self {
        self.bg = None;
        self.reset_bg = true;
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
            self.reset_fg = false;
        } else if other.reset_fg {
            self.fg = None;
            self.reset_fg = true;
        }
        if other.bg.is_some() {
            self.bg = other.bg;
            self.reset_bg = false;
        } else if other.reset_bg {
            self.bg = None;
            self.reset_bg = true;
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

/// Result of parsing a wire color string into an [`anstyle::Color`] or explicit default reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedColor {
    /// Concrete ANSI, 256-color indexed, or 24-bit RGB color.
    Color(Color),
    /// Explicit terminal default reset (`"reset"`).
    Reset,
}

/// Parses a `#RRGGBB` hex string, named ANSI color, `"reset"`, or 256-color index (`"0"`..`"255"`).
pub fn parse_color(raw: &str) -> Option<ParsedColor> {
    let parsed = match parse_wire_color(raw)? {
        WireColor::Reset => ParsedColor::Reset,
        WireColor::Black => ParsedColor::Color(Color::Ansi(AnsiColor::Black)),
        WireColor::Red => ParsedColor::Color(Color::Ansi(AnsiColor::Red)),
        WireColor::Green => ParsedColor::Color(Color::Ansi(AnsiColor::Green)),
        WireColor::Yellow => ParsedColor::Color(Color::Ansi(AnsiColor::Yellow)),
        WireColor::Blue => ParsedColor::Color(Color::Ansi(AnsiColor::Blue)),
        WireColor::Magenta => ParsedColor::Color(Color::Ansi(AnsiColor::Magenta)),
        WireColor::Cyan => ParsedColor::Color(Color::Ansi(AnsiColor::Cyan)),
        WireColor::Gray => ParsedColor::Color(Color::Ansi(AnsiColor::White)),
        WireColor::DarkGray => ParsedColor::Color(Color::Ansi(AnsiColor::BrightBlack)),
        WireColor::LightRed => ParsedColor::Color(Color::Ansi(AnsiColor::BrightRed)),
        WireColor::LightGreen => ParsedColor::Color(Color::Ansi(AnsiColor::BrightGreen)),
        WireColor::LightYellow => ParsedColor::Color(Color::Ansi(AnsiColor::BrightYellow)),
        WireColor::LightBlue => ParsedColor::Color(Color::Ansi(AnsiColor::BrightBlue)),
        WireColor::LightMagenta => ParsedColor::Color(Color::Ansi(AnsiColor::BrightMagenta)),
        WireColor::LightCyan => ParsedColor::Color(Color::Ansi(AnsiColor::BrightCyan)),
        WireColor::White => ParsedColor::Color(Color::Ansi(AnsiColor::BrightWhite)),
        WireColor::Indexed(idx) => ParsedColor::Color(Color::Ansi256(Ansi256Color(idx))),
        WireColor::Rgb(r, g, b) => ParsedColor::Color(rgb(r, g, b)),
    };
    Some(parsed)
}

/// Resolves a [`ThemeStyle`] into a [`Style`], ignoring unrecognized color strings.
pub fn resolve_theme_style(spec: &ThemeStyle) -> Style {
    let mut style = Style::default();
    if let Some(parsed) = spec.fg.as_deref().and_then(parse_color) {
        style = match parsed {
            ParsedColor::Color(color) => style.fg(color),
            ParsedColor::Reset => style.reset_fg(),
        };
    }
    if let Some(parsed) = spec.bg.as_deref().and_then(parse_color) {
        style = match parsed {
            ParsedColor::Color(color) => style.bg(color),
            ParsedColor::Reset => style.reset_bg(),
        };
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
        Color::Ansi256(Ansi256Color(idx)) => contrast_fg_for(ansi256_to_base_color(idx), preferred),
        Color::Ansi(
            AnsiColor::Black
            | AnsiColor::Blue
            | AnsiColor::Red
            | AnsiColor::Magenta
            | AnsiColor::BrightBlack,
        ) => Color::Ansi(AnsiColor::BrightWhite),
        Color::Ansi(_) => Color::Ansi(AnsiColor::Black),
    }
}

const fn ansi256_to_base_color(idx: u8) -> Color {
    match idx {
        0 => Color::Ansi(AnsiColor::Black),
        1 => Color::Ansi(AnsiColor::Red),
        2 => Color::Ansi(AnsiColor::Green),
        3 => Color::Ansi(AnsiColor::Yellow),
        4 => Color::Ansi(AnsiColor::Blue),
        5 => Color::Ansi(AnsiColor::Magenta),
        6 => Color::Ansi(AnsiColor::Cyan),
        7 => Color::Ansi(AnsiColor::White),
        8 => Color::Ansi(AnsiColor::BrightBlack),
        9 => Color::Ansi(AnsiColor::BrightRed),
        10 => Color::Ansi(AnsiColor::BrightGreen),
        11 => Color::Ansi(AnsiColor::BrightYellow),
        12 => Color::Ansi(AnsiColor::BrightBlue),
        13 => Color::Ansi(AnsiColor::BrightMagenta),
        14 => Color::Ansi(AnsiColor::BrightCyan),
        15 => Color::Ansi(AnsiColor::BrightWhite),
        16..=231 => {
            const fn cube_channel(step: u8) -> u8 {
                if step == 0 { 0 } else { 55 + step * 40 }
            }
            let offset = idx - 16;
            let r = cube_channel(offset / 36);
            let g = cube_channel((offset / 6) % 6);
            let b = cube_channel(offset % 6);
            rgb(r, g, b)
        }
        232..=255 => {
            let level = 8 + (idx - 232) * 10;
            rgb(level, level, level)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Ansi256Color, AnsiColor, Color, DARK_CONTRAST_FG, LIGHT_CONTRAST_FG, ParsedColor, Style,
        contrast_fg_for, parse_color, resolve_theme_style, rgb,
    };
    use crate::protocol::ThemeStyle;

    #[test]
    fn parse_color_supports_hex_named_ansi_reset_and_indexed_colors() {
        let cases = [
            ("#b4befe", Some(ParsedColor::Color(rgb(0xb4, 0xbe, 0xfe)))),
            (
                "  #1E1E2E ",
                Some(ParsedColor::Color(rgb(0x1e, 0x1e, 0x2e))),
            ),
            (
                "yellow",
                Some(ParsedColor::Color(Color::Ansi(AnsiColor::Yellow))),
            ),
            (
                "dark-gray",
                Some(ParsedColor::Color(Color::Ansi(AnsiColor::BrightBlack))),
            ),
            (
                "light_blue",
                Some(ParsedColor::Color(Color::Ansi(AnsiColor::BrightBlue))),
            ),
            (
                "bright_white",
                Some(ParsedColor::Color(Color::Ansi(AnsiColor::BrightWhite))),
            ),
            (
                "0",
                Some(ParsedColor::Color(Color::Ansi256(Ansi256Color(0)))),
            ),
            (
                "208",
                Some(ParsedColor::Color(Color::Ansi256(Ansi256Color(208)))),
            ),
            (
                "255",
                Some(ParsedColor::Color(Color::Ansi256(Ansi256Color(255)))),
            ),
            ("256", None),
            ("reset", Some(ParsedColor::Reset)),
            ("#12345", None),
            ("chartreuse", None),
        ];

        for (raw, expected) in cases {
            assert_eq!(parse_color(raw), expected, "raw `{raw}`");
        }
    }

    #[test]
    fn resolve_theme_style_applies_reset_and_indexed_overrides_when_patching() {
        let base = Style::default()
            .fg(rgb(0xcd, 0xd6, 0xf4))
            .bg(rgb(0x31, 0x32, 0x44));
        let override_style = resolve_theme_style(&ThemeStyle {
            fg: Some("208".into()),
            bg: Some("reset".into()),
            ..ThemeStyle::default()
        });
        let patched = base.patch(override_style);
        assert_eq!(patched.fg, Some(Color::Ansi256(Ansi256Color(208))));
        assert_eq!(patched.bg, None);

        let reset_fg = resolve_theme_style(&ThemeStyle {
            fg: Some("reset".into()),
            ..ThemeStyle::default()
        });
        assert_eq!(patched.patch(reset_fg).fg, None);

        let theme_style = resolve_theme_style(&ThemeStyle {
            fg: Some("#89b4fa".into()),
            bg: Some("#45475a".into()),
            ..ThemeStyle::default()
        });
        let combined_reset = theme_style.patch(override_style);
        let two_stage = base.patch(combined_reset);
        assert_eq!(two_stage.fg, Some(Color::Ansi256(Ansi256Color(208))));
        assert_eq!(two_stage.bg, None);

        let recolor = resolve_theme_style(&ThemeStyle {
            bg: Some("blue".into()),
            ..ThemeStyle::default()
        });
        let recolored = base.patch(override_style.patch(recolor));
        assert_eq!(recolored.bg, Some(Color::Ansi(AnsiColor::Blue)));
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
            (
                "ansi256_black_0",
                Color::Ansi256(Ansi256Color(0)),
                None,
                Color::Ansi(AnsiColor::BrightWhite),
            ),
            (
                "ansi256_cube_black_16",
                Color::Ansi256(Ansi256Color(16)),
                None,
                LIGHT_CONTRAST_FG,
            ),
            (
                "ansi256_dark_gray_235",
                Color::Ansi256(Ansi256Color(235)),
                None,
                LIGHT_CONTRAST_FG,
            ),
            (
                "ansi256_cube_white_231",
                Color::Ansi256(Ansi256Color(231)),
                None,
                DARK_CONTRAST_FG,
            ),
            (
                "ansi256_light_gray_255",
                Color::Ansi256(Ansi256Color(255)),
                None,
                DARK_CONTRAST_FG,
            ),
        ];

        for (name, bg, preferred, expected) in cases {
            assert_eq!(contrast_fg_for(bg, preferred), expected, "case `{name}`");
        }
    }
}
