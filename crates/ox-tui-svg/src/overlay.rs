//! On-demand input HUD overlays (keycap badges and mouse click indicators) for SVG frames.

use std::fmt::Write as _;

use ratatui::buffer::Buffer;
use unicode_width::UnicodeWidthStr as _;

use crate::{CELL_H, CELL_W, FONT_FAMILY, PAD_X, PAD_Y, TITLE_BAR_H, write_escaped_xml};

const KEYCAP_CHAR_W: f64 = 7.6;
const KEYCAP_INNER_PAD_X: f64 = 8.0;
const KEYCAP_MIN_W: f64 = 26.0;
const KEYCAP_H: f64 = 22.0;
const KEYCAP_OFFSET_Y: f64 = 5.5;
const KEYCAP_BEVEL_OFFSET_Y: f64 = 7.5;
const KEYCAP_TEXT_OFFSET_Y: f64 = 21.0;
const CHORD_SEP_W: f64 = 14.0;
const BADGE_PAD_X: f64 = 10.0;
const BADGE_H: f64 = 34.0;
const BADGE_MARGIN_X: f64 = 12.0;
const BADGE_BOTTOM_OFFSET: f64 = 122.0;
const BADGE_MIN_TOP_GAP: f64 = 8.0;
const LABEL_GAP: f64 = 9.0;

const CLICK_PILL_CHAR_W: f64 = 6.5;
const CLICK_PILL_PAD_X: f64 = 7.0;
const CLICK_PILL_MIN_W: f64 = 36.0;
const CLICK_PILL_H: f64 = 20.0;
const CLICK_PILL_MARGIN_X: f64 = 8.0;
const CLICK_PILL_MARGIN_Y: f64 = 6.0;

const POINTER_PATH: &str = "M 0 0 L 0 15 L 3.8 11.6 L 6.6 17.5 L 8.8 16.5 L 6.0 10.6 L 11.0 10.6 Z";

/// Optional input HUD overlay rendered on top of an SVG terminal frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputOverlay {
    /// Floating keycap or chord pill rendered at bottom-center above the input box.
    Keycap {
        keys: Vec<String>,
        label: Option<String>,
    },
    /// Pointer cursor, ripple rings, and optional label anchored to a terminal cell.
    MouseClick {
        col: u16,
        row: u16,
        label: Option<String>,
    },
}

impl InputOverlay {
    #[must_use]
    pub fn key(key: impl Into<String>) -> Self {
        Self::Keycap {
            keys: vec![key.into()],
            label: None,
        }
    }

    #[must_use]
    pub fn chord<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Keycap {
            keys: keys.into_iter().map(Into::into).collect(),
            label: None,
        }
    }

    #[must_use]
    pub const fn click(col: u16, row: u16) -> Self {
        Self::MouseClick {
            col,
            row,
            label: None,
        }
    }

    #[must_use]
    pub fn with_label(self, label: impl Into<String>) -> Self {
        let label = Some(label.into());
        match self {
            Self::Keycap { keys, .. } => Self::Keycap { keys, label },
            Self::MouseClick { col, row, .. } => Self::MouseClick { col, row, label },
        }
    }
}

pub(crate) fn write_input_overlay(
    svg: &mut String,
    buffer: &Buffer,
    width: f64,
    height: u32,
    overlay: &InputOverlay,
) {
    match overlay {
        InputOverlay::Keycap { keys, label } => {
            write_keycap_badge(svg, width, height, keys, label.as_deref());
        }
        InputOverlay::MouseClick { col, row, label } => {
            write_mouse_click(svg, buffer, width, height, *col, *row, label.as_deref());
        }
    }
}

fn write_keycap_badge(
    svg: &mut String,
    width: f64,
    height: u32,
    keys: &[String],
    label: Option<&str>,
) {
    if keys.is_empty() {
        return;
    }

    let label = label.filter(|text| !text.is_empty());
    let key_widths: Vec<f64> = keys
        .iter()
        .map(|key| {
            let text_w = display_width_f64(key) * KEYCAP_CHAR_W;
            (text_w + KEYCAP_INNER_PAD_X * 2.0).max(KEYCAP_MIN_W)
        })
        .collect();

    let keys_total_w: f64 = key_widths.iter().sum::<f64>()
        + f64::from(u32::try_from(keys.len().saturating_sub(1)).unwrap_or(0)) * CHORD_SEP_W;
    let label_w = label.map_or(0.0, |text| {
        LABEL_GAP + display_width_f64(text) * KEYCAP_CHAR_W
    });
    let badge_w = BADGE_PAD_X * 2.0 + keys_total_w + label_w;
    let badge_x = ((width - badge_w) / 2.0).max(BADGE_MARGIN_X);
    let min_y = f64::from(TITLE_BAR_H) + BADGE_MIN_TOP_GAP;
    let badge_y = (f64::from(height) - BADGE_BOTTOM_OFFSET).max(min_y);
    let shadow_y = badge_y + 3.0;
    let keycap_y = badge_y + KEYCAP_OFFSET_Y;
    let bevel_y = badge_y + KEYCAP_BEVEL_OFFSET_Y;
    let text_y = badge_y + KEYCAP_TEXT_OFFSET_Y;

    _ = writeln!(svg, r#"    <g font-family="{FONT_FAMILY}">"#);
    _ = writeln!(
        svg,
        r##"      <rect x="{badge_x:.1}" y="{shadow_y:.1}" width="{badge_w:.1}" height="{BADGE_H:.1}" rx="10" ry="10" fill="#11111b" fill-opacity="0.48"/>"##
    );
    _ = writeln!(
        svg,
        r##"      <rect x="{badge_x:.1}" y="{badge_y:.1}" width="{badge_w:.1}" height="{BADGE_H:.1}" rx="10" ry="10" fill="#181825" fill-opacity="0.92" stroke="#585b70" stroke-width="1.2"/>"##
    );

    let mut cursor_x = badge_x + BADGE_PAD_X;
    let mut escaped = String::new();
    for (idx, (key, &cap_w)) in keys.iter().zip(&key_widths).enumerate() {
        if idx > 0 {
            let sep_x = cursor_x + CHORD_SEP_W / 2.0;
            _ = writeln!(
                svg,
                r##"      <text x="{sep_x:.1}" y="{text_y:.1}" fill="#a6adc8" font-size="12" text-anchor="middle">+</text>"##
            );
            cursor_x += CHORD_SEP_W;
        }

        _ = writeln!(
            svg,
            r##"      <rect x="{cursor_x:.1}" y="{bevel_y:.1}" width="{cap_w:.1}" height="{KEYCAP_H:.1}" rx="5" ry="5" fill="#11111b"/>"##
        );
        _ = writeln!(
            svg,
            r##"      <rect x="{cursor_x:.1}" y="{keycap_y:.1}" width="{cap_w:.1}" height="{KEYCAP_H:.1}" rx="5" ry="5" fill="#313244" stroke="#7f849c" stroke-width="1"/>"##
        );
        let text_x = cursor_x + cap_w / 2.0;
        escaped.clear();
        write_escaped_xml(&mut escaped, key);
        _ = writeln!(
            svg,
            r##"      <text x="{text_x:.1}" y="{text_y:.1}" fill="#cdd6f4" font-size="12.5" font-weight="bold" text-anchor="middle">{escaped}</text>"##
        );
        cursor_x += cap_w;
    }

    if let Some(label) = label {
        let label_x = cursor_x + LABEL_GAP;
        escaped.clear();
        write_escaped_xml(&mut escaped, label);
        _ = writeln!(
            svg,
            r##"      <text x="{label_x:.1}" y="{text_y:.1}" fill="#bac2de" font-size="12" text-anchor="start">{escaped}</text>"##
        );
    }

    _ = writeln!(svg, "    </g>");
}

fn write_mouse_click(
    svg: &mut String,
    buffer: &Buffer,
    width: f64,
    height: u32,
    col: u16,
    row: u16,
    label: Option<&str>,
) {
    if col >= buffer.area.width || row >= buffer.area.height {
        return;
    }

    let cx = f64::from(col).mul_add(CELL_W, f64::from(PAD_X)) + CELL_W / 2.0;
    let cy = f64::from(TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H) + f64::from(CELL_H) / 2.0;
    let shadow_x = cx + 1.2;
    let shadow_y = cy + 1.5;

    _ = writeln!(svg, "    <g>");
    _ = writeln!(
        svg,
        r##"      <circle cx="{cx:.1}" cy="{cy:.1}" r="14.0" fill="#89b4fa" fill-opacity="0.16" stroke="#89b4fa" stroke-opacity="0.75" stroke-width="1.5"/>"##
    );
    _ = writeln!(
        svg,
        r##"      <circle cx="{cx:.1}" cy="{cy:.1}" r="7.5" fill="#89b4fa" fill-opacity="0.28" stroke="#b4befe" stroke-width="1.2"/>"##
    );
    _ = writeln!(
        svg,
        r##"      <path transform="translate({shadow_x:.1},{shadow_y:.1})" d="{POINTER_PATH}" fill="#11111b" fill-opacity="0.45"/>"##
    );
    _ = writeln!(
        svg,
        r##"      <path transform="translate({cx:.1},{cy:.1})" d="{POINTER_PATH}" fill="#cdd6f4" stroke="#11111b" stroke-width="1.2" stroke-linejoin="round"/>"##
    );

    if let Some(label) = label.filter(|text| !text.is_empty()) {
        let pill_w = (display_width_f64(label) * CLICK_PILL_CHAR_W + CLICK_PILL_PAD_X * 2.0)
            .max(CLICK_PILL_MIN_W);
        let max_x = (width - pill_w - CLICK_PILL_MARGIN_X).max(CLICK_PILL_MARGIN_X);
        let pill_x = (cx + 14.0).clamp(CLICK_PILL_MARGIN_X, max_x);

        let min_y = f64::from(TITLE_BAR_H) + CLICK_PILL_MARGIN_Y;
        let max_y = (f64::from(height) - CLICK_PILL_H - CLICK_PILL_MARGIN_Y).max(min_y);
        let pill_y = (cy + 10.0).clamp(min_y, max_y);

        let text_x = pill_x + pill_w / 2.0;
        let text_y = pill_y + 13.5;
        let mut escaped = String::with_capacity(label.len());
        write_escaped_xml(&mut escaped, label);

        _ = writeln!(
            svg,
            r##"      <rect x="{pill_x:.1}" y="{pill_y:.1}" width="{pill_w:.1}" height="{CLICK_PILL_H:.1}" rx="5" ry="5" fill="#313244" stroke="#89b4fa" stroke-width="1"/>"##
        );
        _ = writeln!(
            svg,
            r##"      <text x="{text_x:.1}" y="{text_y:.1}" fill="#cdd6f4" font-family="{FONT_FAMILY}" font-size="10.5" font-weight="bold" text-anchor="middle">{escaped}</text>"##
        );
    }

    _ = writeln!(svg, "    </g>");
}

fn display_width_f64(text: &str) -> f64 {
    f64::from(u32::try_from(text.width()).unwrap_or(u32::MAX))
}
