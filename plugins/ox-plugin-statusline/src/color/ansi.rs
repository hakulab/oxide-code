//! ANSI SGR sequence parsing and emission helpers.

use std::borrow::Cow;
use std::fmt::Write as _;

use anstyle::{Ansi256Color, AnsiColor, Color, Effects, Reset, RgbColor};
use anstyle_parse::{Params, Parser, Perform};

use super::{Style, StyledSpan};

/// Parses an ANSI SGR-styled single line into [`StyledSpan`]s.
///
/// Supports 16-color, 256-color, and 24-bit RGB foreground / background codes plus standard SGR
/// effects and resets. Non-SGR escape sequences are stripped cleanly.
pub fn parse_ansi_spans(input: &str) -> Vec<StyledSpan> {
    let mut parser: Parser = Parser::default();
    let mut collector = SpanCollector::default();
    advance_ansi(&mut parser, &mut collector, input);
    collector.finish()
}

#[derive(Default)]
struct SpanCollector {
    spans: Vec<StyledSpan>,
    current_style: Style,
    buf: String,
}

impl SpanCollector {
    fn flush(&mut self) {
        if !self.buf.is_empty() {
            self.spans.push(StyledSpan::styled(
                std::mem::take(&mut self.buf),
                self.current_style,
            ));
        }
    }

    fn finish(mut self) -> Vec<StyledSpan> {
        self.flush();
        self.spans
    }
}

impl Perform for SpanCollector {
    fn print(&mut self, c: char) {
        if !c.is_control() {
            self.buf.push(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        if byte == b'\t' {
            self.buf.push(' ');
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: u8) {
        if action == b'm' && intermediates.is_empty() && !ignore {
            self.flush();
            let flat: Vec<u16> = params.iter().flatten().copied().collect();
            apply_sgr_params(&mut self.current_style, &flat);
        }
    }
}

/// Strips ANSI escape sequences and control characters from plain text, replacing tabs with spaces.
pub fn sanitize_plain_text(input: &str) -> Cow<'_, str> {
    if !input.chars().any(char::is_control) {
        return Cow::Borrowed(input);
    }

    let mut parser: Parser = Parser::default();
    let mut sanitizer = PlainTextSanitizer {
        out: String::with_capacity(input.len()),
    };
    advance_ansi(&mut parser, &mut sanitizer, input);
    Cow::Owned(sanitizer.out)
}

fn advance_ansi<P: Perform>(parser: &mut Parser, perform: &mut P, input: &str) {
    let mut utf8 = [0u8; 4];

    for ch in input.chars() {
        match u32::from(ch) {
            code @ 0x00..=0x7f => {
                if let Ok(byte) = u8::try_from(code) {
                    parser.advance(perform, byte);
                }
            }
            // Translate 8-bit C1 controls (`U+0080..=U+009F`) to their 7-bit ECMA-48 `ESC`
            // equivalents so `anstyle_parse`'s UTF-8 parser processes C1 control sequences.
            // Without translation, it prints them as two-byte UTF-8 characters.
            code @ 0x80..=0x9f => {
                if let Ok(byte) = u8::try_from(code - 0x40) {
                    parser.advance(perform, b'\x1b');
                    parser.advance(perform, byte);
                }
            }
            _ => {
                for &byte in ch.encode_utf8(&mut utf8).as_bytes() {
                    parser.advance(perform, byte);
                }
            }
        }
    }
}

struct PlainTextSanitizer {
    out: String,
}

impl Perform for PlainTextSanitizer {
    fn print(&mut self, c: char) {
        if !c.is_control() {
            self.out.push(c);
        }
    }

    fn execute(&mut self, byte: u8) {
        if byte == b'\t' {
            self.out.push(' ');
        }
    }
}

/// Encodes `spans` into a single ANSI SGR-styled string terminated by `\x1b[0m` when styled.
pub fn render_ansi_line(spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    let mut active = anstyle::Style::new();

    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let target = span.style.to_anstyle();
        if target != active {
            if active != anstyle::Style::new() {
                _ = write!(out, "{Reset}");
            }
            if target != anstyle::Style::new() {
                _ = write!(out, "{}", target.render());
            }
            active = target;
        }
        out.push_str(&span.text);
    }

    if active != anstyle::Style::new() {
        _ = write!(out, "{Reset}");
    }

    out
}

fn apply_sgr_params(style: &mut Style, params: &[u16]) {
    let mut idx = 0usize;

    while idx < params.len() {
        match params[idx] {
            0 => *style = Style::default(),
            1 => *style = style.add_effect(Effects::BOLD),
            2 => *style = style.add_effect(Effects::DIMMED),
            3 => *style = style.add_effect(Effects::ITALIC),
            4 => *style = style.add_effect(Effects::UNDERLINE),
            7 => *style = style.add_effect(Effects::INVERT),
            9 => *style = style.add_effect(Effects::STRIKETHROUGH),
            22 => {
                style.add_effects = style.add_effects.remove(Effects::BOLD | Effects::DIMMED);
            }
            23 => style.add_effects = style.add_effects.remove(Effects::ITALIC),
            24 => style.add_effects = style.add_effects.remove(Effects::UNDERLINE),
            27 => style.add_effects = style.add_effects.remove(Effects::INVERT),
            29 => style.add_effects = style.add_effects.remove(Effects::STRIKETHROUGH),
            30..=37 => style.fg = ansi_color(params[idx] - 30),
            38 => {
                if let Some((color, consumed)) = parse_extended_color(&params[idx + 1..]) {
                    style.fg = Some(color);
                    idx += consumed;
                }
            }
            39 => style.fg = None,
            40..=47 => style.bg = ansi_color(params[idx] - 40),
            48 => {
                if let Some((color, consumed)) = parse_extended_color(&params[idx + 1..]) {
                    style.bg = Some(color);
                    idx += consumed;
                }
            }
            49 => style.bg = None,
            90..=97 => style.fg = ansi_color(params[idx] - 90 + 8),
            100..=107 => style.bg = ansi_color(params[idx] - 100 + 8),
            _ => {}
        }
        idx += 1;
    }
}

const fn ansi_color(index: u16) -> Option<Color> {
    let ansi = match index {
        0 => AnsiColor::Black,
        1 => AnsiColor::Red,
        2 => AnsiColor::Green,
        3 => AnsiColor::Yellow,
        4 => AnsiColor::Blue,
        5 => AnsiColor::Magenta,
        6 => AnsiColor::Cyan,
        7 => AnsiColor::White,
        8 => AnsiColor::BrightBlack,
        9 => AnsiColor::BrightRed,
        10 => AnsiColor::BrightGreen,
        11 => AnsiColor::BrightYellow,
        12 => AnsiColor::BrightBlue,
        13 => AnsiColor::BrightMagenta,
        14 => AnsiColor::BrightCyan,
        15 => AnsiColor::BrightWhite,
        _ => return None,
    };
    Some(Color::Ansi(ansi))
}

fn parse_extended_color(rest: &[u16]) -> Option<(Color, usize)> {
    match *rest {
        [5, idx, ..] => Some((Color::Ansi256(Ansi256Color(u8::try_from(idx).ok()?)), 2)),
        [2, r, g, b, ..] => Some((
            Color::Rgb(RgbColor(
                u8::try_from(r).ok()?,
                u8::try_from(g).ok()?,
                u8::try_from(b).ok()?,
            )),
            4,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use anstyle::Ansi256Color;

    use super::super::{AnsiColor, Color, Effects, Style, StyledSpan, rgb};
    use super::{parse_ansi_spans, render_ansi_line, sanitize_plain_text};

    #[test]
    fn parse_and_render_ansi_roundtrip_preserves_colors_and_effects() {
        let input = concat!(
            "\x1b[1;38;2;166;227;161m",
            "main",
            "\x1b[0m \x1b[33m*2\x1b[0m"
        );
        let spans = parse_ansi_spans(input);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].text, "main");
        assert_eq!(spans[0].style.fg, Some(rgb(166, 227, 161)));
        assert!(spans[0].style.add_effects.contains(Effects::BOLD));
        assert_eq!(spans[1].text, " ");
        assert_eq!(spans[1].style, Style::default());
        assert_eq!(spans[2].text, "*2");
        assert_eq!(spans[2].style.fg, Some(Color::Ansi(AnsiColor::Yellow)));

        let rendered = render_ansi_line(&spans);
        assert_eq!(parse_ansi_spans(&rendered), spans);
    }

    #[test]
    fn parse_and_render_all_color_variants_roundtrip() {
        let colors = [
            Color::Ansi(AnsiColor::Black),
            Color::Ansi(AnsiColor::Red),
            Color::Ansi(AnsiColor::Green),
            Color::Ansi(AnsiColor::Yellow),
            Color::Ansi(AnsiColor::Blue),
            Color::Ansi(AnsiColor::Magenta),
            Color::Ansi(AnsiColor::Cyan),
            Color::Ansi(AnsiColor::White),
            Color::Ansi(AnsiColor::BrightBlack),
            Color::Ansi(AnsiColor::BrightRed),
            Color::Ansi(AnsiColor::BrightGreen),
            Color::Ansi(AnsiColor::BrightYellow),
            Color::Ansi(AnsiColor::BrightBlue),
            Color::Ansi(AnsiColor::BrightMagenta),
            Color::Ansi(AnsiColor::BrightCyan),
            Color::Ansi(AnsiColor::BrightWhite),
            Color::Ansi256(Ansi256Color(196)),
            rgb(12, 34, 56),
        ];

        for color in colors {
            let style = Style::default().fg(color).bg(color);
            let encoded = render_ansi_line(&[StyledSpan::styled("x", style)]);
            let parsed = parse_ansi_spans(&encoded);
            assert_eq!(parsed, vec![StyledSpan::styled("x", style)], "{color:?}");
        }
    }

    #[test]
    fn parse_and_render_effects_and_selective_resets() {
        let all_effects = Style::default()
            .add_effect(Effects::BOLD)
            .add_effect(Effects::DIMMED)
            .add_effect(Effects::ITALIC)
            .add_effect(Effects::UNDERLINE)
            .add_effect(Effects::INVERT)
            .add_effect(Effects::STRIKETHROUGH);

        let encoded = render_ansi_line(&[
            StyledSpan::styled("all", all_effects),
            StyledSpan::raw("plain"),
        ]);
        assert_eq!(
            parse_ansi_spans(&encoded),
            vec![
                StyledSpan::styled("all", all_effects),
                StyledSpan::raw("plain"),
            ]
        );

        let parsed =
            parse_ansi_spans("\x1b[1;2;3;4;7;9;31;42;999;38;9mA\x1b[22;23;24;27;29;39;49mB\x1b[mC");
        assert_eq!(
            parsed,
            vec![
                StyledSpan::styled(
                    "A",
                    all_effects
                        .fg(Color::Ansi(AnsiColor::Red))
                        .bg(Color::Ansi(AnsiColor::Green))
                ),
                StyledSpan::raw("B"),
                StyledSpan::raw("C"),
            ]
        );
    }

    #[test]
    fn parse_ansi_spans_strips_non_sgr_csi_and_osc_sequences() {
        let cases = [
            ("non-sgr CSI", "a\x1b[2Kb", "ab"),
            ("unterminated CSI", "a\x1b[31", "a"),
            ("BEL OSC", "a\x1b]0;title\x07b", "ab"),
            (
                "ST OSC",
                "a \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\",
                "a link",
            ),
            ("non-sgr ESC", "a\x1bMb", "ab"),
            ("SOS string", concat!("a\x1bX", "ignored", "\x1b\\b"), "ab"),
            ("tab becomes space", "a\tb", "a b"),
            (
                "bare C1 controls dropped",
                "a\u{0085}b\u{0088}c\u{009b}",
                "abc",
            ),
            ("8-bit CSI erase stripped", "a\u{009b}2Kb", "ab"),
            (
                "8-bit OSC and ST stripped",
                "a \u{009d}0;title\u{009c} b",
                "a  b",
            ),
        ];

        for (label, input, expected) in cases {
            let text: String = parse_ansi_spans(input)
                .into_iter()
                .map(|span| span.text)
                .collect();
            assert_eq!(text, expected, "{label}");
        }

        let red = Style::default().fg(Color::Ansi(AnsiColor::Red));
        assert_eq!(
            parse_ansi_spans("\x1b[31ma\u{0085}b\u{009b}2Kc\x1b[0m"),
            vec![StyledSpan::styled("abc", red)]
        );
        assert_eq!(
            parse_ansi_spans(concat!("\u{009b}31m", "red", "\u{009b}0m")),
            vec![StyledSpan::styled("red", red)]
        );
    }

    #[test]
    fn sanitize_plain_text_borrows_clean_input_and_strips_controls_and_escapes() {
        let clean = "Test Model · 日本語";
        let borrowed = sanitize_plain_text(clean);
        assert!(matches!(borrowed, Cow::Borrowed(_)));
        assert_eq!(borrowed, clean);

        let cases = [
            ("tab becomes space", "a\tb", "a b"),
            ("newlines and BEL dropped", "a\rb\nc\x07d", "abcd"),
            (
                "CSI SGR and erase stripped",
                concat!("\x1b[31m", "red", "\x1b[0m\x1b[2K"),
                "red",
            ),
            ("OSC title stripped", "a\x1b]0;title\x07b", "ab"),
            (
                "bare C1 controls dropped",
                "a\u{0085}b\u{0088}c\u{009b}",
                "abc",
            ),
            (
                "8-bit CSI SGR stripped",
                concat!("\u{009b}31m", "red", "\u{009b}0m"),
                "red",
            ),
            ("8-bit CSI erase stripped", "a\u{009b}2Kb", "ab"),
            (
                "8-bit OSC and ST stripped",
                "a\u{009d}0;title\u{009c}b",
                "ab",
            ),
            (
                "CJK with escapes and tab",
                "\x1b[32mモデル\t名\n\x1b[0m",
                "モデル 名",
            ),
        ];

        for (label, input, expected) in cases {
            let sanitized = sanitize_plain_text(input);
            assert!(matches!(sanitized, Cow::Owned(_)), "{label}");
            assert_eq!(sanitized, expected, "{label}");
        }
    }

    #[test]
    fn render_ansi_line_merges_adjacent_identical_styles() {
        let style = Style::default().fg(Color::Ansi(AnsiColor::Green));
        let spans = vec![
            StyledSpan::styled("foo", style),
            StyledSpan::styled("", style),
            StyledSpan::styled("bar", style),
        ];
        assert_eq!(
            render_ansi_line(&spans),
            concat!("\x1b[32m", "foobar", "\x1b[0m")
        );
    }
}
