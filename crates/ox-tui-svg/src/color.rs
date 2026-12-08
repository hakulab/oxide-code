//! Terminal color resolution into stack-allocated CSS hex strings.

use std::fmt;

use ratatui::style::{Color, Modifier};

use crate::CanvasPalette;

const ANSI_16: [&str; 16] = [
    "#1c1c1c", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#abb2bf",
    "#5c6370", "#f48771", "#b5e890", "#f0d399", "#82c4ff", "#d898eb", "#78d2dc", "#ffffff",
];

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

#[derive(Debug, Clone, Copy)]
pub(crate) enum ResolvedColor {
    Static(&'static str),
    Hex([u8; 7]),
}

impl ResolvedColor {
    pub(crate) const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self::Hex([
            b'#',
            HEX_DIGITS[(r >> 4) as usize],
            HEX_DIGITS[(r & 0x0f) as usize],
            HEX_DIGITS[(g >> 4) as usize],
            HEX_DIGITS[(g & 0x0f) as usize],
            HEX_DIGITS[(b >> 4) as usize],
            HEX_DIGITS[(b & 0x0f) as usize],
        ])
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            Self::Hex(buf) => std::str::from_utf8(buf).expect("hex color bytes are ASCII"),
        }
    }
}

impl PartialEq for ResolvedColor {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for ResolvedColor {}

impl fmt::Display for ResolvedColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub(crate) const fn resolved_cell_fg(
    fg: Color,
    bg: Color,
    modifier: Modifier,
    canvas: CanvasPalette,
) -> ResolvedColor {
    if modifier.contains(Modifier::REVERSED) {
        resolve_color(bg, canvas.bg)
    } else {
        resolve_color(fg, canvas.fg)
    }
}

pub(crate) const fn resolved_cell_bg(
    fg: Color,
    bg: Color,
    modifier: Modifier,
    canvas: CanvasPalette,
) -> ResolvedColor {
    if modifier.contains(Modifier::REVERSED) {
        resolve_color(fg, canvas.fg)
    } else {
        resolve_color(bg, canvas.bg)
    }
}

const fn resolve_color(color: Color, default_hex: &'static str) -> ResolvedColor {
    match color {
        Color::Reset => ResolvedColor::Static(default_hex),
        Color::Black => ResolvedColor::Static(ANSI_16[0]),
        Color::Red => ResolvedColor::Static(ANSI_16[1]),
        Color::Green => ResolvedColor::Static(ANSI_16[2]),
        Color::Yellow => ResolvedColor::Static(ANSI_16[3]),
        Color::Blue => ResolvedColor::Static(ANSI_16[4]),
        Color::Magenta => ResolvedColor::Static(ANSI_16[5]),
        Color::Cyan => ResolvedColor::Static(ANSI_16[6]),
        Color::Gray => ResolvedColor::Static(ANSI_16[7]),
        Color::DarkGray => ResolvedColor::Static(ANSI_16[8]),
        Color::LightRed => ResolvedColor::Static(ANSI_16[9]),
        Color::LightGreen => ResolvedColor::Static(ANSI_16[10]),
        Color::LightYellow => ResolvedColor::Static(ANSI_16[11]),
        Color::LightBlue => ResolvedColor::Static(ANSI_16[12]),
        Color::LightMagenta => ResolvedColor::Static(ANSI_16[13]),
        Color::LightCyan => ResolvedColor::Static(ANSI_16[14]),
        Color::White => ResolvedColor::Static(ANSI_16[15]),
        Color::Rgb(r, g, b) => ResolvedColor::from_rgb(r, g, b),
        Color::Indexed(idx) => resolve_indexed_color(idx),
    }
}

const fn resolve_indexed_color(idx: u8) -> ResolvedColor {
    match idx {
        0..=15 => ResolvedColor::Static(ANSI_16[idx as usize]),
        16..=231 => {
            let offset = idx - 16;
            let r = cube_component(offset / 36);
            let g = cube_component((offset % 36) / 6);
            let b = cube_component(offset % 6);
            ResolvedColor::from_rgb(r, g, b)
        }
        232..=255 => {
            let level = 8 + (idx - 232) * 10;
            ResolvedColor::from_rgb(level, level, level)
        }
    }
}

const fn cube_component(step: u8) -> u8 {
    if step == 0 { 0 } else { 55 + step * 40 }
}
