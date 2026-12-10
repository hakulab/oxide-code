//! ANSI SGR sequence parsing and emission helpers.

use std::fmt::Write as _;

use super::{Color, Modifiers, Style, StyledSpan};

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
    use super::super::{Color, Modifiers, Style, StyledSpan};
    use super::{parse_ansi_spans, render_ansi_line};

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
    fn parse_and_render_all_color_variants_roundtrip() {
        let cases = [
            (Color::Black, "30", "40"),
            (Color::Red, "31", "41"),
            (Color::Green, "32", "42"),
            (Color::Yellow, "33", "43"),
            (Color::Blue, "34", "44"),
            (Color::Magenta, "35", "45"),
            (Color::Cyan, "36", "46"),
            (Color::Gray, "37", "47"),
            (Color::DarkGray, "90", "100"),
            (Color::LightRed, "91", "101"),
            (Color::LightGreen, "92", "102"),
            (Color::LightYellow, "93", "103"),
            (Color::LightBlue, "94", "104"),
            (Color::LightMagenta, "95", "105"),
            (Color::LightCyan, "96", "106"),
            (Color::White, "97", "107"),
            (Color::Indexed(196), "38;5;196", "48;5;196"),
            (Color::Rgb(12, 34, 56), "38;2;12;34;56", "48;2;12;34;56"),
        ];

        for (color, fg_code, bg_code) in cases {
            let style = Style::default().fg(color).bg(color);
            let encoded = render_ansi_line(&[StyledSpan::styled("x", style)]);
            assert_eq!(
                encoded,
                format!("\x1b[{fg_code};{bg_code}mx\x1b[0m"),
                "{color:?}"
            );

            let parsed = parse_ansi_spans(&encoded);
            assert_eq!(parsed, vec![StyledSpan::styled("x", style)], "{color:?}");
        }

        let reset_line = render_ansi_line(&[StyledSpan::styled(
            "r",
            Style::default().fg(Color::Reset).bg(Color::Reset),
        )]);
        assert_eq!(reset_line, "\x1b[39;49mr\x1b[0m");
    }

    #[test]
    fn parse_and_render_modifiers_and_selective_resets() {
        let all_mods = Style::default()
            .add_modifier(Modifiers::BOLD)
            .add_modifier(Modifiers::DIM)
            .add_modifier(Modifiers::ITALIC)
            .add_modifier(Modifiers::UNDERLINED)
            .add_modifier(Modifiers::REVERSED)
            .add_modifier(Modifiers::CROSSED_OUT);

        let encoded = render_ansi_line(&[
            StyledSpan::styled("all", all_mods),
            StyledSpan::raw("plain"),
        ]);
        assert_eq!(
            encoded,
            concat!("\x1b[1;2;3;4;7;9m", "all", "\x1b[0m", "plain")
        );

        let parsed =
            parse_ansi_spans("\x1b[1;2;3;4;7;9;31;42;999;38;9mA\x1b[22;23;24;27;29;39;49mB\x1b[mC");
        assert_eq!(
            parsed,
            vec![
                StyledSpan::styled("A", all_mods.fg(Color::Red).bg(Color::Green)),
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
            ("unknown ESC", "a\x1bXb", "a\x1bXb"),
        ];

        for (label, input, expected) in cases {
            let text: String = parse_ansi_spans(input)
                .into_iter()
                .map(|span| span.text)
                .collect();
            assert_eq!(text, expected, "{label}");
        }
    }

    #[test]
    fn render_ansi_line_merges_adjacent_identical_styles() {
        let style = Style::default().fg(Color::Green);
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
