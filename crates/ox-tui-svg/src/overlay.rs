//! On-demand input HUD overlays for SVG frames.

use std::fmt::Write as _;

use indoc::writedoc;
use ratatui::buffer::Buffer;
use unicode_width::UnicodeWidthStr as _;

use crate::{CELL_H, CELL_W, FONT_FAMILY, PAD_X, PAD_Y, TITLE_BAR_H, write_escaped_xml};

const KEYCAP_CHAR_W: f64 = 9.8;
const KEYCAP_INNER_PAD_X: f64 = 10.5;
const KEYCAP_MIN_W: f64 = 34.0;
const KEYCAP_H: f64 = 29.0;
const KEYCAP_OFFSET_Y: f64 = 7.0;
const KEYCAP_BEVEL_OFFSET_Y: f64 = 9.5;
const KEYCAP_TEXT_OFFSET_Y: f64 = 27.0;
const CHORD_SEP_W: f64 = 18.0;
const BADGE_PAD_X: f64 = 13.0;
const BADGE_H: f64 = 44.0;
const BADGE_MARGIN_X: f64 = 12.0;
const BADGE_VIEWPORT_Y_RATIO: f64 = 0.70;
const BADGE_MIN_TOP_GAP: f64 = 8.0;
const BADGE_MIN_BOTTOM_GAP: f64 = 8.0;
const LABEL_GAP: f64 = 12.0;

const CLICK_PILL_CHAR_W: f64 = 6.5;
const CLICK_PILL_PAD_X: f64 = 7.0;
const CLICK_PILL_MIN_W: f64 = 36.0;
const CLICK_PILL_H: f64 = 20.0;
const CLICK_PILL_MARGIN_X: f64 = 8.0;
const CLICK_PILL_MARGIN_Y: f64 = 6.0;
const RIPPLE_MIN_R: f64 = 4.0;
const RIPPLE_MAX_R: f64 = 24.0;
const RIPPLE_MAX_STROKE_OPACITY: f32 = 0.55;
const RIPPLE_MAX_FILL_OPACITY: f32 = 0.22;

const POINTER_PATH: &str =
    "M 0 0 L 0 19.5 L 4.9 15.1 L 8.6 22.8 L 11.4 21.5 L 7.8 13.8 L 14.3 13.8 Z";
const INDENT: &str = "    ";

/// Optional input HUD overlay rendered on top of an SVG terminal frame.
#[derive(Debug, Clone, PartialEq)]
pub enum InputOverlay {
    /// Floating keycap or chord pill rendered centered in the lower-middle of the viewport.
    Keycap {
        keys: Vec<String>,
        label: Option<String>,
        opacity: f32,
    },
    /// Pointer cursor, optional expanding click ripple, and optional label in fractional cell
    /// coordinates.
    MouseClick {
        col: f64,
        row: f64,
        label: Option<String>,
        pressed: bool,
        ripple_progress: Option<f32>,
        opacity: f32,
    },
}

impl InputOverlay {
    #[must_use]
    pub fn key(key: impl Into<String>) -> Self {
        Self::Keycap {
            keys: vec![key.into()],
            label: None,
            opacity: 1.0,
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
            opacity: 1.0,
        }
    }

    #[must_use]
    pub fn click(col: u16, row: u16) -> Self {
        Self::pointer(f64::from(col), f64::from(row))
    }

    #[must_use]
    pub const fn pointer(col: f64, row: f64) -> Self {
        Self::MouseClick {
            col,
            row,
            label: None,
            pressed: false,
            ripple_progress: None,
            opacity: 1.0,
        }
    }

    #[must_use]
    pub fn with_label(self, label: impl Into<String>) -> Self {
        let label = Some(label.into());
        match self {
            Self::Keycap { keys, opacity, .. } => Self::Keycap {
                keys,
                label,
                opacity,
            },
            Self::MouseClick {
                col,
                row,
                pressed,
                ripple_progress,
                opacity,
                ..
            } => Self::MouseClick {
                col,
                row,
                label,
                pressed,
                ripple_progress,
                opacity,
            },
        }
    }

    /// Sets the pressed state for a mouse pointer overlay.
    #[must_use]
    pub fn with_pressed(self, pressed: bool) -> Self {
        match self {
            Self::Keycap { .. } => self,
            Self::MouseClick {
                col,
                row,
                label,
                ripple_progress,
                opacity,
                ..
            } => Self::MouseClick {
                col,
                row,
                label,
                pressed,
                ripple_progress,
                opacity,
            },
        }
    }

    /// Sets the expanding click ripple progress, clamped to `0.0..=1.0`, for a mouse overlay.
    #[must_use]
    pub fn with_ripple(self, progress: f32) -> Self {
        let ripple_progress = Some(normalize_unit(progress));
        match self {
            Self::Keycap { .. } => self,
            Self::MouseClick {
                col,
                row,
                label,
                pressed,
                opacity,
                ..
            } => Self::MouseClick {
                col,
                row,
                label,
                pressed,
                ripple_progress,
                opacity,
            },
        }
    }

    /// Sets the overlay opacity, clamped to `0.0..=1.0`.
    #[must_use]
    pub fn with_opacity(self, opacity: f32) -> Self {
        let opacity = normalize_unit(opacity);
        match self {
            Self::Keycap { keys, label, .. } => Self::Keycap {
                keys,
                label,
                opacity,
            },
            Self::MouseClick {
                col,
                row,
                label,
                pressed,
                ripple_progress,
                ..
            } => Self::MouseClick {
                col,
                row,
                label,
                pressed,
                ripple_progress,
                opacity,
            },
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
        InputOverlay::Keycap {
            keys,
            label,
            opacity,
        } => {
            let opacity = normalize_unit(*opacity);
            if opacity <= 0.0 {
                return;
            }
            write_keycap_badge(svg, width, height, keys, label.as_deref(), opacity);
        }
        InputOverlay::MouseClick {
            col,
            row,
            label,
            pressed,
            ripple_progress,
            opacity,
        } => {
            let opacity = normalize_unit(*opacity);
            if opacity <= 0.0 {
                return;
            }
            write_mouse_click(
                svg,
                buffer,
                width,
                height,
                MouseClickParams {
                    col: *col,
                    row: *row,
                    label: label.as_deref(),
                    pressed: *pressed,
                    ripple_progress: ripple_progress.map(normalize_unit),
                    opacity,
                },
            );
        }
    }
}

#[derive(Clone, Copy)]
struct MouseClickParams<'a> {
    col: f64,
    row: f64,
    label: Option<&'a str>,
    pressed: bool,
    ripple_progress: Option<f32>,
    opacity: f32,
}

fn write_keycap_badge(
    svg: &mut String,
    width: f64,
    height: u32,
    keys: &[String],
    label: Option<&str>,
    opacity: f32,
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
    let max_y = (f64::from(height) - BADGE_H - BADGE_MIN_BOTTOM_GAP).max(min_y);
    let target_y = f64::from(height).mul_add(BADGE_VIEWPORT_Y_RATIO, -(BADGE_H / 2.0));
    let badge_y = target_y.clamp(min_y, max_y);
    let shadow_y = badge_y + 4.0;
    let keycap_y = badge_y + KEYCAP_OFFSET_Y;
    let bevel_y = badge_y + KEYCAP_BEVEL_OFFSET_Y;
    let text_y = badge_y + KEYCAP_TEXT_OFFSET_Y;
    let group_open = format_group_open(Some(FONT_FAMILY), opacity);

    _ = writedoc!(
        svg,
        r##"
        {INDENT}{group_open}
        {INDENT}  <rect x="{badge_x:.1}" y="{shadow_y:.1}" width="{badge_w:.1}" height="{BADGE_H:.1}" rx="12" ry="12" fill="#11111b" fill-opacity="0.48"/>
        {INDENT}  <rect x="{badge_x:.1}" y="{badge_y:.1}" width="{badge_w:.1}" height="{BADGE_H:.1}" rx="12" ry="12" fill="#181825" fill-opacity="0.92" stroke="#585b70" stroke-width="1.5"/>
        "##
    );

    let mut cursor_x = badge_x + BADGE_PAD_X;
    let mut escaped = String::new();
    for (idx, (key, &cap_w)) in keys.iter().zip(&key_widths).enumerate() {
        if idx > 0 {
            let sep_x = cursor_x + CHORD_SEP_W / 2.0;
            _ = writeln!(
                svg,
                r##"{INDENT}  <text x="{sep_x:.1}" y="{text_y:.1}" fill="#a6adc8" font-size="15.5" text-anchor="middle">+</text>"##
            );
            cursor_x += CHORD_SEP_W;
        }

        let text_x = cursor_x + cap_w / 2.0;
        escaped.clear();
        write_escaped_xml(&mut escaped, key);
        _ = writedoc!(
            svg,
            r##"
            {INDENT}  <rect x="{cursor_x:.1}" y="{bevel_y:.1}" width="{cap_w:.1}" height="{KEYCAP_H:.1}" rx="6" ry="6" fill="#11111b"/>
            {INDENT}  <rect x="{cursor_x:.1}" y="{keycap_y:.1}" width="{cap_w:.1}" height="{KEYCAP_H:.1}" rx="6" ry="6" fill="#313244" stroke="#7f849c" stroke-width="1.2"/>
            {INDENT}  <text x="{text_x:.1}" y="{text_y:.1}" fill="#cdd6f4" font-size="16" font-weight="bold" text-anchor="middle">{escaped}</text>
            "##
        );
        cursor_x += cap_w;
    }

    if let Some(label) = label {
        let label_x = cursor_x + LABEL_GAP;
        escaped.clear();
        write_escaped_xml(&mut escaped, label);
        _ = writeln!(
            svg,
            r##"{INDENT}  <text x="{label_x:.1}" y="{text_y:.1}" fill="#bac2de" font-size="15.5" text-anchor="start">{escaped}</text>"##
        );
    }

    _ = writeln!(svg, "{INDENT}</g>");
}

fn write_mouse_click(
    svg: &mut String,
    buffer: &Buffer,
    width: f64,
    height: u32,
    params: MouseClickParams<'_>,
) {
    let MouseClickParams {
        col,
        row,
        label,
        pressed,
        ripple_progress,
        opacity,
    } = params;
    if !col.is_finite()
        || !row.is_finite()
        || col < 0.0
        || row < 0.0
        || col >= f64::from(buffer.area.width)
        || row >= f64::from(buffer.area.height)
    {
        return;
    }

    let cx = col.mul_add(CELL_W, f64::from(PAD_X)) + CELL_W / 2.0;
    let cy =
        row.mul_add(f64::from(CELL_H), f64::from(TITLE_BAR_H + PAD_Y)) + f64::from(CELL_H) / 2.0;
    let shadow_x = cx + 1.8;
    let shadow_y = cy + 2.4;
    let group_open = format_group_open(None, opacity);
    let shadow_transform = format_pointer_transform(shadow_x, shadow_y, pressed);
    let pointer_transform = format_pointer_transform(cx, cy, pressed);

    _ = writeln!(svg, "{INDENT}{group_open}");

    if let Some(progress) = ripple_progress
        && progress < 1.0
    {
        let radius = f64::from(progress).mul_add(RIPPLE_MAX_R - RIPPLE_MIN_R, RIPPLE_MIN_R);
        let fade = 1.0 - progress;
        let fill_opacity = RIPPLE_MAX_FILL_OPACITY * fade;
        let stroke_opacity = RIPPLE_MAX_STROKE_OPACITY * fade;
        _ = writeln!(
            svg,
            r##"{INDENT}  <circle cx="{cx:.1}" cy="{cy:.1}" r="{radius:.1}" fill="#89b4fa" fill-opacity="{fill_opacity:.2}" stroke="#89b4fa" stroke-opacity="{stroke_opacity:.2}" stroke-width="1.6"/>"##
        );
    }

    _ = writedoc!(
        svg,
        r##"
        {INDENT}  <path transform="{shadow_transform}" d="{POINTER_PATH}" fill="#11111b" fill-opacity="0.38"/>
        {INDENT}  <path transform="{pointer_transform}" d="{POINTER_PATH}" fill="#1e1e2e" stroke="#ffffff" stroke-width="1.5" stroke-linejoin="round"/>
        "##
    );

    if let Some(label) = label.filter(|text| !text.is_empty()) {
        let pill_w = (display_width_f64(label) * CLICK_PILL_CHAR_W + CLICK_PILL_PAD_X * 2.0)
            .max(CLICK_PILL_MIN_W);
        let max_x = (width - pill_w - CLICK_PILL_MARGIN_X).max(CLICK_PILL_MARGIN_X);
        let pill_x = (cx + 18.0).clamp(CLICK_PILL_MARGIN_X, max_x);

        let min_y = f64::from(TITLE_BAR_H) + CLICK_PILL_MARGIN_Y;
        let max_y = (f64::from(height) - CLICK_PILL_H - CLICK_PILL_MARGIN_Y).max(min_y);
        let pill_y = (cy + 14.0).clamp(min_y, max_y);

        let text_x = pill_x + pill_w / 2.0;
        let text_y = pill_y + 13.5;
        let mut escaped = String::with_capacity(label.len());
        write_escaped_xml(&mut escaped, label);

        _ = writedoc!(
            svg,
            r##"
            {INDENT}  <rect x="{pill_x:.1}" y="{pill_y:.1}" width="{pill_w:.1}" height="{CLICK_PILL_H:.1}" rx="5" ry="5" fill="#313244" stroke="#89b4fa" stroke-width="1"/>
            {INDENT}  <text x="{text_x:.1}" y="{text_y:.1}" fill="#cdd6f4" font-family="{FONT_FAMILY}" font-size="10.5" font-weight="bold" text-anchor="middle">{escaped}</text>
            "##
        );
    }

    _ = writeln!(svg, "{INDENT}</g>");
}

fn format_pointer_transform(x: f64, y: f64, pressed: bool) -> String {
    if pressed {
        format!("translate({x:.1},{y:.1}) scale(0.90)")
    } else {
        format!("translate({x:.1},{y:.1})")
    }
}

fn format_group_open(font_family: Option<&str>, opacity: f32) -> String {
    let mut parts = vec!["<g".to_owned()];
    if let Some(family) = font_family {
        parts.push(format!(r#"font-family="{family}""#));
    }
    if opacity < 1.0 {
        parts.push(format!(r#"opacity="{opacity:.2}""#));
    }
    format!("{}>", parts.join(" "))
}

fn normalize_unit(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn display_width_f64(text: &str) -> f64 {
    f64::from(u32::try_from(text.width()).unwrap_or(u32::MAX))
}
