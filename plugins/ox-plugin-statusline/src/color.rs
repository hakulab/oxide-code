//! Standalone ANSI color, style, WCAG contrast, SGR parsing, and SGR emission helpers.

use std::fmt::Write as _;

use unicode_width::UnicodeWidthStr as _;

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

/// Parses an ANSI SGR-styled single line into [`StyledSpan`]s.
///
/// Supports 16-color, 256-color, and 24-bit RGB foreground / background codes plus standard SGR
/// modifiers and resets. Non-SGR CSI and OSC sequences are stripped cleanly.
pub fn parse_ansi_spans(input: &str) -> Vec<StyledSpan> {
    let mut spans = Vec::new();
    let mut current_style = Style::default();
    let mut buf = String::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    if !buf.is_empty() {
                        spans.push(StyledSpan::styled(std::mem::take(&mut buf), current_style));
                    }
                    let start = i + 2;
                    let mut end = start;
                    while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                        end += 1;
                    }
                    if end < bytes.len() {
                        if bytes[end] == b'm' {
                            apply_sgr_params(&mut current_style, &input[start..end]);
                        }
                        i = end + 1;
                        continue;
                    }
                    break;
                }
                b']' => {
                    let mut end = i + 2;
                    while end < bytes.len() {
                        if bytes[end] == 0x07 {
                            end += 1;
                            break;
                        }
                        if bytes[end] == 0x1b && end + 1 < bytes.len() && bytes[end + 1] == b'\\' {
                            end += 2;
                            break;
                        }
                        end += 1;
                    }
                    i = end;
                    continue;
                }
                _ => {}
            }
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        buf.push(ch);
        i += ch.len_utf8();
    }

    if !buf.is_empty() {
        spans.push(StyledSpan::styled(buf, current_style));
    }

    spans
}

fn apply_sgr_params(style: &mut Style, raw: &str) {
    if raw.is_empty() {
        *style = Style::default();
        return;
    }

    let params: Vec<u16> = raw
        .split([';', ':'])
        .map(|part| part.parse::<u16>().unwrap_or(0))
        .collect();
    let mut idx = 0usize;

    while idx < params.len() {
        match params[idx] {
            0 => *style = Style::default(),
            1 => *style = style.add_modifier(Modifiers::BOLD),
            2 => *style = style.add_modifier(Modifiers::DIM),
            3 => *style = style.add_modifier(Modifiers::ITALIC),
            4 => *style = style.add_modifier(Modifiers::UNDERLINED),
            7 => *style = style.add_modifier(Modifiers::REVERSED),
            9 => *style = style.add_modifier(Modifiers::CROSSED_OUT),
            22 => {
                style.add_modifier.remove(Modifiers::BOLD);
                style.add_modifier.remove(Modifiers::DIM);
            }
            23 => style.add_modifier.remove(Modifiers::ITALIC),
            24 => style.add_modifier.remove(Modifiers::UNDERLINED),
            27 => style.add_modifier.remove(Modifiers::REVERSED),
            29 => style.add_modifier.remove(Modifiers::CROSSED_OUT),
            30..=37 => style.fg = standard_color(params[idx] - 30),
            38 => {
                if let Some((color, consumed)) = parse_extended_color(&params[idx + 1..]) {
                    style.fg = Some(color);
                    idx += consumed;
                }
            }
            39 => style.fg = None,
            40..=47 => style.bg = standard_color(params[idx] - 40),
            48 => {
                if let Some((color, consumed)) = parse_extended_color(&params[idx + 1..]) {
                    style.bg = Some(color);
                    idx += consumed;
                }
            }
            49 => style.bg = None,
            90..=97 => style.fg = bright_color(params[idx] - 90),
            100..=107 => style.bg = bright_color(params[idx] - 100),
            _ => {}
        }
        idx += 1;
    }
}

fn parse_extended_color(rest: &[u16]) -> Option<(Color, usize)> {
    match *rest {
        [5, idx, ..] => Some((Color::Indexed(u8::try_from(idx).ok()?), 2)),
        [2, r, g, b, ..] => Some((
            Color::Rgb(
                u8::try_from(r).ok()?,
                u8::try_from(g).ok()?,
                u8::try_from(b).ok()?,
            ),
            4,
        )),
        _ => None,
    }
}

const fn standard_color(offset: u16) -> Option<Color> {
    match offset {
        0 => Some(Color::Black),
        1 => Some(Color::Red),
        2 => Some(Color::Green),
        3 => Some(Color::Yellow),
        4 => Some(Color::Blue),
        5 => Some(Color::Magenta),
        6 => Some(Color::Cyan),
        7 => Some(Color::Gray),
        _ => None,
    }
}

const fn bright_color(offset: u16) -> Option<Color> {
    match offset {
        0 => Some(Color::DarkGray),
        1 => Some(Color::LightRed),
        2 => Some(Color::LightGreen),
        3 => Some(Color::LightYellow),
        4 => Some(Color::LightBlue),
        5 => Some(Color::LightMagenta),
        6 => Some(Color::LightCyan),
        7 => Some(Color::White),
        _ => None,
    }
}

/// Encodes `spans` into a single ANSI SGR-styled string terminated by `\x1b[0m` when styled.
pub fn render_ansi_line(spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    let mut active_style = Style::default();
    let mut has_active_sgr = false;

    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let target = normalize_style(span.style);
        if target != active_style {
            write_sgr_transition(&mut out, target, has_active_sgr);
            active_style = target;
            has_active_sgr = !target.is_plain();
        }
        out.push_str(&span.text);
    }

    if has_active_sgr {
        out.push_str("\x1b[0m");
    }

    out
}

const fn normalize_style(style: Style) -> Style {
    Style {
        fg: style.fg,
        bg: style.bg,
        add_modifier: style.add_modifier,
        sub_modifier: Modifiers::NONE,
    }
}

fn write_sgr_transition(out: &mut String, style: Style, reset_first: bool) {
    if style.is_plain() {
        if reset_first {
            out.push_str("\x1b[0m");
        }
        return;
    }

    out.push_str("\x1b[");
    let mut wrote_any = false;
    let push_sep = |buf: &mut String, wrote: &mut bool| {
        if *wrote {
            buf.push(';');
        }
        *wrote = true;
    };

    if reset_first {
        push_sep(out, &mut wrote_any);
        out.push('0');
    }

    if style.add_modifier.contains(Modifiers::BOLD) {
        push_sep(out, &mut wrote_any);
        out.push('1');
    }
    if style.add_modifier.contains(Modifiers::DIM) {
        push_sep(out, &mut wrote_any);
        out.push('2');
    }
    if style.add_modifier.contains(Modifiers::ITALIC) {
        push_sep(out, &mut wrote_any);
        out.push('3');
    }
    if style.add_modifier.contains(Modifiers::UNDERLINED) {
        push_sep(out, &mut wrote_any);
        out.push('4');
    }
    if style.add_modifier.contains(Modifiers::REVERSED) {
        push_sep(out, &mut wrote_any);
        out.push('7');
    }
    if style.add_modifier.contains(Modifiers::CROSSED_OUT) {
        push_sep(out, &mut wrote_any);
        out.push('9');
    }

    if let Some(fg) = style.fg {
        push_sep(out, &mut wrote_any);
        write_sgr_color(out, fg, true);
    }
    if let Some(bg) = style.bg {
        push_sep(out, &mut wrote_any);
        write_sgr_color(out, bg, false);
    }

    out.push('m');
}

fn write_sgr_color(out: &mut String, color: Color, is_fg: bool) {
    let base: u8 = if is_fg { 30 } else { 40 };
    let bright_base: u8 = if is_fg { 90 } else { 100 };
    let ext: u8 = if is_fg { 38 } else { 48 };
    let reset: u8 = if is_fg { 39 } else { 49 };

    match color {
        Color::Reset => _ = write!(out, "{reset}"),
        Color::Black => _ = write!(out, "{base}"),
        Color::Red => _ = write!(out, "{}", base + 1),
        Color::Green => _ = write!(out, "{}", base + 2),
        Color::Yellow => _ = write!(out, "{}", base + 3),
        Color::Blue => _ = write!(out, "{}", base + 4),
        Color::Magenta => _ = write!(out, "{}", base + 5),
        Color::Cyan => _ = write!(out, "{}", base + 6),
        Color::Gray => _ = write!(out, "{}", base + 7),
        Color::DarkGray => _ = write!(out, "{bright_base}"),
        Color::LightRed => _ = write!(out, "{}", bright_base + 1),
        Color::LightGreen => _ = write!(out, "{}", bright_base + 2),
        Color::LightYellow => _ = write!(out, "{}", bright_base + 3),
        Color::LightBlue => _ = write!(out, "{}", bright_base + 4),
        Color::LightMagenta => _ = write!(out, "{}", bright_base + 5),
        Color::LightCyan => _ = write!(out, "{}", bright_base + 6),
        Color::White => _ = write!(out, "{}", bright_base + 7),
        Color::Indexed(idx) => _ = write!(out, "{ext};5;{idx}"),
        Color::Rgb(r, g, b) => _ = write!(out, "{ext};2;{r};{g};{b}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Color, DARK_CONTRAST_FG, LIGHT_CONTRAST_FG, Modifiers, Style, StyledSpan, contrast_fg_for,
        parse_ansi_spans, parse_color, render_ansi_line,
    };

    #[test]
    fn parse_color_supports_hex_and_named_ansi_colors() {
        assert_eq!(parse_color("#b4befe"), Some(Color::Rgb(0xb4, 0xbe, 0xfe)));
        assert_eq!(
            parse_color("  #1E1E2E "),
            Some(Color::Rgb(0x1e, 0x1e, 0x2e))
        );
        assert_eq!(parse_color("yellow"), Some(Color::Yellow));
        assert_eq!(parse_color("dark-gray"), Some(Color::DarkGray));
        assert_eq!(parse_color("light_blue"), Some(Color::LightBlue));
        assert_eq!(parse_color("reset"), Some(Color::Reset));
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color("chartreuse"), None);
    }

    #[test]
    fn contrast_fg_for_picks_dark_on_light_and_light_on_dark() {
        assert_eq!(
            contrast_fg_for(Color::Rgb(0xf9, 0xe2, 0xaf), None),
            DARK_CONTRAST_FG
        );
        assert_eq!(
            contrast_fg_for(Color::Rgb(0x1e, 0x1e, 0x2e), None),
            LIGHT_CONTRAST_FG
        );
        let preferred_dark = Color::Rgb(0x11, 0x11, 0x1b);
        assert_eq!(
            contrast_fg_for(Color::Rgb(0xb4, 0xbe, 0xfe), Some(preferred_dark)),
            preferred_dark
        );
        assert_eq!(contrast_fg_for(Color::Blue, None), Color::White);
        assert_eq!(contrast_fg_for(Color::Yellow, None), Color::Black);
    }

    #[test]
    fn parse_and_render_ansi_roundtrip_preserves_colors_and_modifiers() {
        let input = concat!(
            "\x1b[1;38;2;166;227;161m",
            "main",
            "\x1b[0m \x1b[33m*2\x1b[0m"
        );
        let spans = parse_ansi_spans(input);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].text, "main");
        assert_eq!(spans[0].style.fg, Some(Color::Rgb(166, 227, 161)));
        assert!(spans[0].style.add_modifier.contains(Modifiers::BOLD));
        assert_eq!(spans[1].text, " ");
        assert_eq!(spans[1].style, Style::default());
        assert_eq!(spans[2].text, "*2");
        assert_eq!(spans[2].style.fg, Some(Color::Yellow));

        let rendered = render_ansi_line(&spans);
        assert_eq!(rendered, input);
    }

    #[test]
    fn render_ansi_line_merges_adjacent_identical_styles() {
        let style = Style::default().fg(Color::Green);
        let spans = vec![
            StyledSpan::styled("foo", style),
            StyledSpan::styled("bar", style),
        ];
        assert_eq!(
            render_ansi_line(&spans),
            concat!("\x1b[32m", "foobar", "\x1b[0m")
        );
    }
}
