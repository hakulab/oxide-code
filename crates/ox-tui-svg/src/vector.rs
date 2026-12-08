//! Vector primitives for box-drawing, gutter, powerline, and pill-cap glyphs.

use std::fmt::Write as _;

use ratatui::buffer::Buffer;
use ratatui::style::Modifier;

use crate::color::{ResolvedColor, resolved_cell_fg};
use crate::{CELL_H, CELL_W, CanvasPalette, PAD_X, PAD_Y, TITLE_BAR_H};

const BOX_STROKE: f64 = 1.2;
const SEAM_OVERLAP: f64 = 0.5;

#[derive(Debug, Clone, Copy)]
pub(crate) enum VectorGlyph {
    /// Box-drawing line segments connecting `(up, down, left, right)` from cell center.
    Box {
        up: bool,
        down: bool,
        left: bool,
        right: bool,
    },
    /// Rounded box-drawing corner (`╭`, `╮`, `╰`, `╯`).
    RoundedCorner { up: bool, left: bool },
    /// Left one-quarter vertical bar (`▎`, U+258E).
    LeftQuarterBlock,
    /// Powerline right-pointing triangle (``, U+E0B0).
    PowerlineRight,
    /// Powerline left-pointing triangle (``, U+E0B2).
    PowerlineLeft,
    /// Rounded right pill cap (``, U+E0B4).
    PillRight,
    /// Rounded left pill cap (``, U+E0B6).
    PillLeft,
}

#[derive(Debug, Clone, Copy)]
enum Axis {
    Horizontal,
    Vertical,
}

impl Axis {
    fn cell_origin_and_size(self, index: u16) -> (f64, f64) {
        match self {
            Self::Horizontal => (f64::from(index).mul_add(CELL_W, f64::from(PAD_X)), CELL_W),
            Self::Vertical => (
                f64::from(TITLE_BAR_H + PAD_Y + u32::from(index) * CELL_H),
                f64::from(CELL_H),
            ),
        }
    }

    const fn cross(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }
}

#[derive(Clone, Copy)]
struct AxisRun {
    start: f64,
    end: f64,
    fg: ResolvedColor,
    dim: bool,
}

pub(crate) fn write_box_drawing(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let mut layer = String::new();
    write_box_runs(&mut layer, buffer, canvas, Axis::Horizontal);
    write_box_runs(&mut layer, buffer, canvas, Axis::Vertical);
    write_point_vector_glyphs(&mut layer, buffer, canvas);
    if layer.is_empty() {
        return;
    }
    _ = writeln!(svg, "    <g>");
    svg.push_str(&layer);
    _ = writeln!(svg, "    </g>");
}

fn write_box_runs(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette, axis: Axis) {
    let area = buffer.area;
    let half = BOX_STROKE / 2.0;
    let (outer_len, inner_len) = match axis {
        Axis::Horizontal => (area.height, area.width),
        Axis::Vertical => (area.width, area.height),
    };

    for outer in 0..outer_len {
        let (cross_origin, cross_size) = axis.cross().cell_origin_and_size(outer);
        let cross_pos = cross_origin + cross_size / 2.0 - half;
        let mut active: Option<AxisRun> = None;

        for inner in 0..inner_len {
            let (col, row) = match axis {
                Axis::Horizontal => (inner, outer),
                Axis::Vertical => (outer, inner),
            };
            let cell = &buffer[(area.x + col, area.y + row)];
            let Some(VectorGlyph::Box {
                up,
                down,
                left,
                right,
            }) = classify_vector_glyph(cell.symbol())
            else {
                flush_box_run(svg, active.take(), axis, cross_pos);
                continue;
            };
            let (has_start, has_end) = match axis {
                Axis::Horizontal => (left, right),
                Axis::Vertical => (up, down),
            };
            if !has_start && !has_end {
                flush_box_run(svg, active.take(), axis, cross_pos);
                continue;
            }

            let (origin, size) = axis.cell_origin_and_size(inner);
            let center = origin + size / 2.0;
            let start = if has_start { origin } else { center - half };
            let end = if has_end {
                origin + size
            } else {
                center + half
            };
            let fg = resolved_cell_fg(cell.fg, cell.bg, cell.modifier, canvas);
            let dim = cell.modifier.contains(Modifier::DIM);

            if let Some(run) = active.as_mut()
                && run.fg == fg
                && run.dim == dim
                && (start - run.end).abs() < 0.01
            {
                run.end = end;
            } else {
                flush_box_run(svg, active.take(), axis, cross_pos);
                active = Some(AxisRun {
                    start,
                    end,
                    fg,
                    dim,
                });
            }
        }
        flush_box_run(svg, active, axis, cross_pos);
    }
}

fn flush_box_run(svg: &mut String, run: Option<AxisRun>, axis: Axis, cross_pos: f64) {
    let Some(run) = run else {
        return;
    };
    let len = run.end - run.start;
    let (x, y, w, h) = match axis {
        Axis::Horizontal => (run.start, cross_pos, len, BOX_STROKE),
        Axis::Vertical => (cross_pos, run.start, BOX_STROKE, len),
    };
    let fg = run.fg;
    let opacity = if run.dim {
        r#" fill-opacity="0.6""#
    } else {
        ""
    };
    _ = writeln!(
        svg,
        r#"      <rect x="{x:.2}" y="{y:.2}" width="{w:.2}" height="{h:.2}" fill="{fg}"{opacity}/>"#
    );
}

fn write_point_vector_glyphs(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    for row in 0..area.height {
        for col in 0..area.width {
            let cell = &buffer[(area.x + col, area.y + row)];
            let Some(glyph) = classify_vector_glyph(cell.symbol()) else {
                continue;
            };
            if matches!(glyph, VectorGlyph::Box { .. }) {
                continue;
            }
            let fg = resolved_cell_fg(cell.fg, cell.bg, cell.modifier, canvas);
            let dim = cell.modifier.contains(Modifier::DIM);
            write_point_vector_glyph(svg, col, row, glyph, fg, dim);
        }
    }
}

fn write_point_vector_glyph(
    svg: &mut String,
    col: u16,
    row: u16,
    glyph: VectorGlyph,
    fg: ResolvedColor,
    dim: bool,
) {
    let x0 = f64::from(col).mul_add(CELL_W, f64::from(PAD_X));
    let y0 = f64::from(TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H);
    let x1 = x0 + CELL_W;
    let y1 = y0 + f64::from(CELL_H);
    let cx = x0 + CELL_W / 2.0;
    let cy = y0 + f64::from(CELL_H) / 2.0;
    let opacity = if dim { r#" fill-opacity="0.6""# } else { "" };

    match glyph {
        VectorGlyph::Box { .. } => {}
        VectorGlyph::RoundedCorner { up, left } => {
            let r = CELL_W / 2.0;
            let stroke_opacity = if dim { r#" stroke-opacity="0.6""# } else { "" };
            let hx = if left { x0 } else { x1 };
            let vy = if up { y0 } else { y1 };
            let curve_y = if up { cy - r } else { cy + r };
            _ = writeln!(
                svg,
                r#"      <path d="M {cx:.2} {vy:.2} L {cx:.2} {curve_y:.2} Q {cx:.2} {cy:.2} {hx:.2} {cy:.2}" fill="none" stroke="{fg}" stroke-width="{BOX_STROKE:.2}"{stroke_opacity}/>"#
            );
        }
        VectorGlyph::LeftQuarterBlock => {
            let w = CELL_W * 0.25;
            _ = writeln!(
                svg,
                r#"      <rect x="{x0:.2}" y="{y0:.2}" width="{w:.2}" height="{CELL_H}" fill="{fg}"{opacity}/>"#
            );
        }
        VectorGlyph::PowerlineRight => {
            let inner_x = x0 - SEAM_OVERLAP;
            _ = writeln!(
                svg,
                r#"      <path d="M {inner_x:.2} {y0:.2} L {x0:.2} {y0:.2} L {x1:.2} {cy:.2} L {x0:.2} {y1:.2} L {inner_x:.2} {y1:.2} Z" fill="{fg}"{opacity}/>"#
            );
        }
        VectorGlyph::PowerlineLeft => {
            let inner_x = x1 + SEAM_OVERLAP;
            _ = writeln!(
                svg,
                r#"      <path d="M {inner_x:.2} {y0:.2} L {x1:.2} {y0:.2} L {x0:.2} {cy:.2} L {x1:.2} {y1:.2} L {inner_x:.2} {y1:.2} Z" fill="{fg}"{opacity}/>"#
            );
        }
        VectorGlyph::PillRight => {
            let rx = CELL_W;
            let ry = f64::from(CELL_H) / 2.0;
            let inner_x = x0 - SEAM_OVERLAP;
            _ = writeln!(
                svg,
                r#"      <path d="M {inner_x:.2} {y0:.2} L {x0:.2} {y0:.2} A {rx:.2} {ry:.2} 0 0 1 {x0:.2} {y1:.2} L {inner_x:.2} {y1:.2} Z" fill="{fg}"{opacity}/>"#
            );
        }
        VectorGlyph::PillLeft => {
            let rx = CELL_W;
            let ry = f64::from(CELL_H) / 2.0;
            let inner_x = x1 + SEAM_OVERLAP;
            _ = writeln!(
                svg,
                r#"      <path d="M {inner_x:.2} {y0:.2} L {x1:.2} {y0:.2} A {rx:.2} {ry:.2} 0 0 0 {x1:.2} {y1:.2} L {inner_x:.2} {y1:.2} Z" fill="{fg}"{opacity}/>"#
            );
        }
    }
}

pub(crate) fn classify_vector_glyph(symbol: &str) -> Option<VectorGlyph> {
    match symbol {
        "│" => Some(VectorGlyph::Box {
            up: true,
            down: true,
            left: false,
            right: false,
        }),
        "─" => Some(VectorGlyph::Box {
            up: false,
            down: false,
            left: true,
            right: true,
        }),
        "┌" => Some(VectorGlyph::Box {
            up: false,
            down: true,
            left: false,
            right: true,
        }),
        "┐" => Some(VectorGlyph::Box {
            up: false,
            down: true,
            left: true,
            right: false,
        }),
        "└" => Some(VectorGlyph::Box {
            up: true,
            down: false,
            left: false,
            right: true,
        }),
        "┘" => Some(VectorGlyph::Box {
            up: true,
            down: false,
            left: true,
            right: false,
        }),
        "├" => Some(VectorGlyph::Box {
            up: true,
            down: true,
            left: false,
            right: true,
        }),
        "┤" => Some(VectorGlyph::Box {
            up: true,
            down: true,
            left: true,
            right: false,
        }),
        "┬" => Some(VectorGlyph::Box {
            up: false,
            down: true,
            left: true,
            right: true,
        }),
        "┴" => Some(VectorGlyph::Box {
            up: true,
            down: false,
            left: true,
            right: true,
        }),
        "┼" => Some(VectorGlyph::Box {
            up: true,
            down: true,
            left: true,
            right: true,
        }),
        "╭" => Some(VectorGlyph::RoundedCorner {
            up: false,
            left: false,
        }),
        "╮" => Some(VectorGlyph::RoundedCorner {
            up: false,
            left: true,
        }),
        "╰" => Some(VectorGlyph::RoundedCorner {
            up: true,
            left: false,
        }),
        "╯" => Some(VectorGlyph::RoundedCorner {
            up: true,
            left: true,
        }),
        "▎" => Some(VectorGlyph::LeftQuarterBlock),
        "\u{e0b0}" => Some(VectorGlyph::PowerlineRight),
        "\u{e0b2}" => Some(VectorGlyph::PowerlineLeft),
        "\u{e0b4}" => Some(VectorGlyph::PillRight),
        "\u{e0b6}" => Some(VectorGlyph::PillLeft),
        _ => None,
    }
}
