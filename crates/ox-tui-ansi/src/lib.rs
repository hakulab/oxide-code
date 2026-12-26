//! Deterministic [`ratatui::buffer::Buffer`] and widget rendering to minimal-diff ANSI SGR lines.

use std::fmt::Write as _;
use std::str::FromStr as _;

use anstyle::{Ansi256Color, AnsiColor, Color as AnsiValue, Effects, Reset, RgbColor, Style};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthStr as _;

/// Skips wide-glyph continuation cells, trims trailing default-styled spaces, and emits a trailing
/// reset (`\x1b[0m`) only when a row ends with non-default styling.
#[must_use]
pub fn buffer_to_ansi(buffer: &Buffer) -> Vec<String> {
    let area = buffer.area;
    let mut lines = Vec::with_capacity(usize::from(area.height));
    let mut row_cells = Vec::with_capacity(usize::from(area.width));

    for y in area.top()..area.bottom() {
        row_cells.clear();
        let mut x = area.left();
        while x < area.right() {
            let cell = &buffer[(x, y)];
            let symbol = cell.symbol();
            let style = cell_style(cell.fg, cell.bg, cell.modifier);
            row_cells.push((symbol, style));

            let width = u16::try_from(symbol.width()).unwrap_or(1).max(1);
            x = x.saturating_add(width);
        }

        while let Some(&(symbol, style)) = row_cells.last() {
            if style == Style::new() && (symbol == " " || symbol.is_empty()) {
                _ = row_cells.pop();
            } else {
                break;
            }
        }

        let mut line = String::new();
        let mut current = Style::new();
        for &(symbol, style) in &row_cells {
            write_style_transition(&mut line, current, style);
            current = style;
            line.push_str(symbol);
        }
        if current != Style::new() {
            _ = write!(line, "{Reset}");
        }
        lines.push(line);
    }

    lines
}

#[must_use]
pub fn render_widget_to_ansi(
    width: u16,
    height: u16,
    draw: impl FnOnce(&mut Frame<'_>),
) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend initialization is infallible");
    _ = terminal.draw(draw).expect("TestBackend draw is infallible");
    buffer_to_ansi(terminal.backend().buffer())
}

/// Accepts a color name, 256-color index, or `#RRGGBB` hex string, trimming whitespace and
/// normalizing `_` to `-`.
#[must_use]
pub fn parse_color(raw: &str) -> Option<Color> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('_') {
        Color::from_str(&trimmed.replace('_', "-")).ok()
    } else {
        Color::from_str(trimmed).ok()
    }
}

fn cell_style(fg: Color, bg: Color, modifier: Modifier) -> Style {
    Style::new()
        .fg_color(map_color(fg))
        .bg_color(map_color(bg))
        .effects(map_modifiers(modifier))
}

const fn map_color(color: Color) -> Option<AnsiValue> {
    match color {
        Color::Reset => None,
        Color::Black => Some(AnsiValue::Ansi(AnsiColor::Black)),
        Color::Red => Some(AnsiValue::Ansi(AnsiColor::Red)),
        Color::Green => Some(AnsiValue::Ansi(AnsiColor::Green)),
        Color::Yellow => Some(AnsiValue::Ansi(AnsiColor::Yellow)),
        Color::Blue => Some(AnsiValue::Ansi(AnsiColor::Blue)),
        Color::Magenta => Some(AnsiValue::Ansi(AnsiColor::Magenta)),
        Color::Cyan => Some(AnsiValue::Ansi(AnsiColor::Cyan)),
        Color::Gray => Some(AnsiValue::Ansi(AnsiColor::White)),
        Color::DarkGray => Some(AnsiValue::Ansi(AnsiColor::BrightBlack)),
        Color::LightRed => Some(AnsiValue::Ansi(AnsiColor::BrightRed)),
        Color::LightGreen => Some(AnsiValue::Ansi(AnsiColor::BrightGreen)),
        Color::LightYellow => Some(AnsiValue::Ansi(AnsiColor::BrightYellow)),
        Color::LightBlue => Some(AnsiValue::Ansi(AnsiColor::BrightBlue)),
        Color::LightMagenta => Some(AnsiValue::Ansi(AnsiColor::BrightMagenta)),
        Color::LightCyan => Some(AnsiValue::Ansi(AnsiColor::BrightCyan)),
        Color::White => Some(AnsiValue::Ansi(AnsiColor::BrightWhite)),
        Color::Indexed(idx) => Some(AnsiValue::Ansi256(Ansi256Color(idx))),
        Color::Rgb(r, g, b) => Some(AnsiValue::Rgb(RgbColor(r, g, b))),
    }
}

fn map_modifiers(modifier: Modifier) -> Effects {
    let mut effects = Effects::new();
    if modifier.contains(Modifier::BOLD) {
        effects = effects.insert(Effects::BOLD);
    }
    if modifier.contains(Modifier::DIM) {
        effects = effects.insert(Effects::DIMMED);
    }
    if modifier.contains(Modifier::ITALIC) {
        effects = effects.insert(Effects::ITALIC);
    }
    if modifier.contains(Modifier::UNDERLINED) {
        effects = effects.insert(Effects::UNDERLINE);
    }
    if modifier.contains(Modifier::REVERSED) {
        effects = effects.insert(Effects::INVERT);
    }
    if modifier.contains(Modifier::CROSSED_OUT) {
        effects = effects.insert(Effects::STRIKETHROUGH);
    }
    effects
}

fn write_style_transition(out: &mut String, current: Style, next: Style) {
    if current == next {
        return;
    }
    if next == Style::new() {
        _ = write!(out, "{Reset}");
        return;
    }

    let cleared_foreground = current.get_fg_color().is_some() && next.get_fg_color().is_none();
    let cleared_background = current.get_bg_color().is_some() && next.get_bg_color().is_none();
    let current_effects = current.get_effects();
    let next_effects = next.get_effects();
    let cleared_effects = current_effects.remove(next_effects) != Effects::new();

    if cleared_foreground || cleared_background || cleared_effects {
        _ = write!(out, "{Reset}{}", next.render());
        return;
    }

    let mut delta = Style::new();
    if next.get_fg_color() != current.get_fg_color() {
        delta = delta.fg_color(next.get_fg_color());
    }
    if next.get_bg_color() != current.get_bg_color() {
        delta = delta.bg_color(next.get_bg_color());
    }
    delta = delta.effects(next_effects.remove(current_effects));
    _ = write!(out, "{}", delta.render());
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::Paragraph;

    use super::{buffer_to_ansi, parse_color, render_widget_to_ansi};

    #[test]
    fn buffer_to_ansi_trims_default_trailing_spaces_without_emitting_reset() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 2));
        buf.set_string(0, 0, "hello", Style::default());

        let lines = buffer_to_ansi(&buf);
        assert_eq!(lines, vec!["hello", ""]);
    }

    #[test]
    fn buffer_to_ansi_preserves_styled_trailing_space_and_resets_at_eol() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 1));
        buf.set_string(0, 0, "hi ", Style::default().bg(Color::Blue));

        let lines = buffer_to_ansi(&buf);
        assert_eq!(lines, vec!["\x1b[44mhi \x1b[0m"]);
    }

    #[test]
    fn buffer_to_ansi_emits_minimal_diff_sgr_across_colors_and_modifiers() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 1));
        buf.set_string(
            0,
            0,
            "AB",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        );
        buf.set_string(
            2,
            0,
            "CD",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        );
        buf.set_string(4, 0, "EF", Style::default().fg(Color::Green));
        buf.set_string(6, 0, "GH", Style::default());

        let lines = buffer_to_ansi(&buf);
        assert_eq!(
            lines,
            vec!["\x1b[1m\x1b[31mAB\x1b[32mCD\x1b[0m\x1b[32mEF\x1b[0mGH"]
        );

        let mut transitions = Buffer::empty(Rect::new(0, 0, 10, 1));
        transitions.set_string(0, 0, "A", Style::default().fg(Color::Red).bg(Color::Blue));
        transitions.set_string(1, 0, "B", Style::default().bg(Color::Blue));
        transitions.set_string(2, 0, "C", Style::default().fg(Color::Red).bg(Color::Blue));
        transitions.set_string(3, 0, "D", Style::default().fg(Color::Red));
        transitions.set_string(
            4,
            0,
            "E",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        );

        assert_eq!(
            buffer_to_ansi(&transitions),
            vec!["\x1b[31m\x1b[44mA\x1b[0m\x1b[44mB\x1b[31mC\x1b[0m\x1b[31mD\x1b[1mE\x1b[0m"]
        );
    }

    #[test]
    fn buffer_to_ansi_supports_ansi16_indexed_rgb_and_all_modifiers() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 4));
        buf.set_string(0, 0, "a", Style::default().fg(Color::DarkGray));
        buf.set_string(1, 0, "b", Style::default().fg(Color::LightCyan));
        buf.set_string(2, 0, "c", Style::default().fg(Color::Indexed(208)));
        buf.set_string(
            3,
            0,
            "d",
            Style::default()
                .fg(Color::Rgb(1, 2, 3))
                .bg(Color::Rgb(4, 5, 6)),
        );

        let all_mods = Modifier::BOLD
            | Modifier::DIM
            | Modifier::ITALIC
            | Modifier::UNDERLINED
            | Modifier::REVERSED
            | Modifier::CROSSED_OUT;
        buf.set_string(0, 1, "M", Style::default().add_modifier(all_mods));
        buf.set_string(0, 2, "W", Style::default().fg(Color::White));
        buf.set_string(0, 3, "G", Style::default().fg(Color::Gray));

        let lines = buffer_to_ansi(&buf);
        assert_eq!(
            lines[0],
            "\x1b[90ma\x1b[96mb\x1b[38;5;208mc\x1b[38;2;1;2;3m\x1b[48;2;4;5;6md\x1b[0m"
        );
        assert!(lines[1].contains("\x1b[1m"));
        assert!(lines[1].contains("\x1b[2m"));
        assert!(lines[1].contains("\x1b[3m"));
        assert!(lines[1].contains("\x1b[4m"));
        assert!(lines[1].contains("\x1b[7m"));
        assert!(lines[1].contains("\x1b[9m"));
        assert!(lines[1].ends_with("M\x1b[0m"));
        assert_eq!(lines[2], "\x1b[97mW\x1b[0m");
        assert_eq!(lines[3], "\x1b[37mG\x1b[0m");
    }

    #[test]
    fn buffer_to_ansi_skips_wide_cjk_continuation_cells() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        buf.set_string(0, 0, "中文!", Style::default().fg(Color::Yellow));

        let lines = buffer_to_ansi(&buf);
        assert_eq!(lines, vec!["\x1b[33m中文!\x1b[0m"]);
    }

    #[test]
    fn render_widget_to_ansi_renders_paragraph_to_styled_lines() {
        let lines = render_widget_to_ansi(12, 2, |frame| {
            let area = frame.area();
            let widget = Paragraph::new(vec![
                Line::from(vec![
                    Span::styled("ok", Style::default().fg(Color::Green)),
                    Span::raw(" "),
                    Span::styled("日本語", Style::default().fg(Color::Cyan)),
                ]),
                Line::from("plain"),
            ]);
            frame.render_widget(widget, area);
        });

        assert_eq!(
            lines,
            vec!["\x1b[32mok\x1b[0m \x1b[36m日本語\x1b[0m", "plain"]
        );
    }

    #[test]
    fn parse_color_handles_named_underscored_indexed_hex_and_invalid() {
        assert_eq!(parse_color("red"), Some(Color::Red));
        assert_eq!(parse_color("  light_blue "), Some(Color::LightBlue));
        assert_eq!(parse_color("dark_gray"), Some(Color::DarkGray));
        assert_eq!(parse_color("208"), Some(Color::Indexed(208)));
        assert_eq!(parse_color("#ff00aa"), Some(Color::Rgb(255, 0, 170)));
        assert_eq!(parse_color("reset"), Some(Color::Reset));
        assert_eq!(parse_color(""), None);
        assert_eq!(parse_color("   "), None);
        assert_eq!(parse_color("not_a_color"), None);
    }
}
