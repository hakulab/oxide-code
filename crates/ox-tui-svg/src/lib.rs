//! Deterministic [`ratatui::buffer::Buffer`] to SVG terminal window renderer.
//!
//! Renders terminal cells onto a fixed monospace grid with crisp vector primitives for box-drawing
//! and vertical-bar glyphs so tables, borders, and gutters align cleanly across every SVG viewer.

use std::fmt::Write as _;

use indoc::writedoc;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use unicode_width::UnicodeWidthStr as _;

const CELL_W: f64 = 7.8;
const CELL_H: u32 = 18;
const FONT_SIZE: u32 = 13;
const BASELINE_OFFSET: u32 = 13;
const PAD_X: u32 = 16;
const PAD_Y: u32 = 12;
const TITLE_BAR_H: u32 = 34;
const BOX_STROKE: f64 = 1.2;
const SEAM_OVERLAP: f64 = 0.5;

const FONT_FAMILY: &str =
    "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, 'Liberation Mono', monospace";

const ANSI_16: [&str; 16] = [
    "#1c1c1c", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#abb2bf",
    "#5c6370", "#f48771", "#b5e890", "#f0d399", "#82c4ff", "#d898eb", "#78d2dc", "#ffffff",
];

/// Window chrome and default foreground / background colors for an SVG terminal snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanvasPalette {
    /// Default terminal background color (CSS hex, e.g. `#141218`).
    pub bg: &'static str,
    /// Default terminal foreground color (CSS hex, e.g. `#e6e0e9`).
    pub fg: &'static str,
    /// Title bar background color.
    pub chrome_bg: &'static str,
    /// Outer window frame and title bar divider stroke color.
    pub border: &'static str,
    /// Title bar label text color.
    pub title_fg: &'static str,
}

/// Configuration for rendering a [`Buffer`] into an SVG terminal window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvgOptions {
    /// Window title displayed in the title bar and `aria-label`.
    pub title: String,
    /// Window chrome and default cell colors.
    pub canvas: CanvasPalette,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunStyle {
    fg: String,
    modifier: Modifier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextRun {
    start_col: u16,
    cols: u16,
    style: RunStyle,
    text: String,
}

#[derive(Debug, Clone, Copy)]
enum VectorGlyph {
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

/// Renders a Ratatui [`Buffer`] into a deterministic, self-contained SVG string.
#[must_use]
pub fn render_buffer_to_svg(buffer: &Buffer, options: &SvgOptions) -> String {
    let area = buffer.area;
    let width = f64::from(area.width).mul_add(CELL_W, f64::from(PAD_X * 2));
    let height = TITLE_BAR_H + u32::from(area.height) * CELL_H + PAD_Y * 2;
    let title = escape_xml(&options.title);
    let title_x = width / 2.0;
    let canvas = options.canvas;
    let bg_color = canvas.bg;
    let chrome_bg = canvas.chrome_bg;
    let border = canvas.border;
    let title_fg = canvas.title_fg;

    let mut svg = String::new();
    _ = writedoc!(
        svg,
        r##"
        <svg xmlns="http://www.w3.org/2000/svg" width="{width:.1}" height="{height}" viewBox="0 0 {width:.1} {height}" role="img" aria-label="{title}">
          <defs>
            <clipPath id="window-clip"><rect x="0" y="0" width="{width:.1}" height="{height}" rx="10" ry="10"/></clipPath>
          </defs>
          <g clip-path="url(#window-clip)">
            <rect x="0" y="0" width="{width:.1}" height="{height}" fill="{bg_color}"/>
            <rect x="0" y="0" width="{width:.1}" height="{TITLE_BAR_H}" fill="{chrome_bg}"/>
            <line x1="0" y1="{TITLE_BAR_H}" x2="{width:.1}" y2="{TITLE_BAR_H}" stroke="{border}" stroke-width="1"/>
            <circle cx="18" cy="17" r="5" fill="#ff5f56"/>
            <circle cx="34" cy="17" r="5" fill="#ffbd2e"/>
            <circle cx="50" cy="17" r="5" fill="#27c93f"/>
            <text x="{title_x:.1}" y="21" fill="{title_fg}" font-family="{FONT_FAMILY}" font-size="12" text-anchor="middle">{title}</text>
        "##
    );

    write_background_fills(&mut svg, buffer, canvas);
    write_box_drawing(&mut svg, buffer, canvas);
    write_text_rows(&mut svg, buffer, canvas);

    let border_w = width - 1.0;
    let border_h = height - 1;
    _ = writedoc!(
        svg,
        r#"
          </g>
          <rect x="0.5" y="0.5" width="{border_w:.1}" height="{border_h}" rx="9.5" ry="9.5" fill="none" stroke="{border}" stroke-width="1"/>
        </svg>
        "#
    );
    svg
}

fn write_background_fills(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    _ = writeln!(svg, "    <g>");
    for row in 0..area.height {
        write_background_row(svg, buffer, row, canvas);
    }
    _ = writeln!(svg, "    </g>");
}

fn write_background_row(svg: &mut String, buffer: &Buffer, row: u16, canvas: CanvasPalette) {
    let area = buffer.area;
    let mut col = 0;
    while col < area.width {
        let cell = &buffer[(area.x + col, area.y + row)];
        let bg = resolved_cell_bg(cell.fg, cell.bg, cell.modifier, canvas);
        if bg == canvas.bg {
            col += 1;
            continue;
        }
        let start = col;
        col += 1;
        while col < area.width {
            let next = &buffer[(area.x + col, area.y + row)];
            if resolved_cell_bg(next.fg, next.bg, next.modifier, canvas) != bg {
                break;
            }
            col += 1;
        }
        let x = f64::from(start).mul_add(CELL_W, f64::from(PAD_X));
        let y = TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H;
        let w = f64::from(col - start) * CELL_W;
        _ = writeln!(
            svg,
            r#"      <rect x="{x:.1}" y="{y}" width="{w:.1}" height="{CELL_H}" fill="{bg}"/>"#
        );
    }
}

struct AxisRun {
    start: f64,
    end: f64,
    fg: String,
    dim: bool,
}

fn write_box_drawing(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let mut layer = String::new();
    write_horizontal_box_runs(&mut layer, buffer, canvas);
    write_vertical_box_runs(&mut layer, buffer, canvas);
    write_point_vector_glyphs(&mut layer, buffer, canvas);
    if layer.is_empty() {
        return;
    }
    _ = writeln!(svg, "    <g>");
    svg.push_str(&layer);
    _ = writeln!(svg, "    </g>");
}

fn write_horizontal_box_runs(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    let half = BOX_STROKE / 2.0;

    for row in 0..area.height {
        let y0 = f64::from(TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H);
        let y = y0 + f64::from(CELL_H) / 2.0 - half;
        let mut active: Option<AxisRun> = None;

        for col in 0..area.width {
            let cell = &buffer[(area.x + col, area.y + row)];
            let Some(VectorGlyph::Box { left, right, .. }) = classify_vector_glyph(cell.symbol())
            else {
                flush_horizontal_run(svg, active.take(), y);
                continue;
            };
            if !left && !right {
                flush_horizontal_run(svg, active.take(), y);
                continue;
            }

            let x0 = f64::from(col).mul_add(CELL_W, f64::from(PAD_X));
            let cx = x0 + CELL_W / 2.0;
            let hx0 = if left { x0 } else { cx - half };
            let hx1 = if right { x0 + CELL_W } else { cx + half };
            let fg = resolved_cell_fg(cell.fg, cell.bg, cell.modifier, canvas);
            let dim = cell.modifier.contains(Modifier::DIM);

            if let Some(run) = active.as_mut()
                && run.fg == fg
                && run.dim == dim
                && (hx0 - run.end).abs() < 0.01
            {
                run.end = hx1;
            } else {
                flush_horizontal_run(svg, active.take(), y);
                active = Some(AxisRun {
                    start: hx0,
                    end: hx1,
                    fg,
                    dim,
                });
            }
        }
        flush_horizontal_run(svg, active, y);
    }
}

fn flush_horizontal_run(svg: &mut String, run: Option<AxisRun>, y: f64) {
    let Some(run) = run else {
        return;
    };
    let w = run.end - run.start;
    let x = run.start;
    let fg = run.fg;
    let opacity = if run.dim {
        r#" fill-opacity="0.6""#
    } else {
        ""
    };
    _ = writeln!(
        svg,
        r#"      <rect x="{x:.2}" y="{y:.2}" width="{w:.2}" height="{BOX_STROKE:.2}" fill="{fg}"{opacity}/>"#
    );
}

fn write_vertical_box_runs(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    let half = BOX_STROKE / 2.0;

    for col in 0..area.width {
        let x0 = f64::from(col).mul_add(CELL_W, f64::from(PAD_X));
        let x = x0 + CELL_W / 2.0 - half;
        let mut active: Option<AxisRun> = None;

        for row in 0..area.height {
            let cell = &buffer[(area.x + col, area.y + row)];
            let Some(VectorGlyph::Box { up, down, .. }) = classify_vector_glyph(cell.symbol())
            else {
                flush_vertical_run(svg, active.take(), x);
                continue;
            };
            if !up && !down {
                flush_vertical_run(svg, active.take(), x);
                continue;
            }

            let y0 = f64::from(TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H);
            let cy = y0 + f64::from(CELL_H) / 2.0;
            let vy0 = if up { y0 } else { cy - half };
            let vy1 = if down {
                y0 + f64::from(CELL_H)
            } else {
                cy + half
            };
            let fg = resolved_cell_fg(cell.fg, cell.bg, cell.modifier, canvas);
            let dim = cell.modifier.contains(Modifier::DIM);

            if let Some(run) = active.as_mut()
                && run.fg == fg
                && run.dim == dim
                && (vy0 - run.end).abs() < 0.01
            {
                run.end = vy1;
            } else {
                flush_vertical_run(svg, active.take(), x);
                active = Some(AxisRun {
                    start: vy0,
                    end: vy1,
                    fg,
                    dim,
                });
            }
        }
        flush_vertical_run(svg, active, x);
    }
}

fn flush_vertical_run(svg: &mut String, run: Option<AxisRun>, x: f64) {
    let Some(run) = run else {
        return;
    };
    let h = run.end - run.start;
    let y = run.start;
    let fg = run.fg;
    let opacity = if run.dim {
        r#" fill-opacity="0.6""#
    } else {
        ""
    };
    _ = writeln!(
        svg,
        r#"      <rect x="{x:.2}" y="{y:.2}" width="{BOX_STROKE:.2}" height="{h:.2}" fill="{fg}"{opacity}/>"#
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
            write_point_vector_glyph(svg, col, row, glyph, &fg, dim);
        }
    }
}

fn write_point_vector_glyph(
    svg: &mut String,
    col: u16,
    row: u16,
    glyph: VectorGlyph,
    fg: &str,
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

fn classify_vector_glyph(symbol: &str) -> Option<VectorGlyph> {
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

fn write_text_rows(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    _ = writeln!(
        svg,
        r#"    <g font-family="{FONT_FAMILY}" font-size="{FONT_SIZE}">"#
    );
    for row in 0..area.height {
        let runs = collect_text_runs(buffer, row, canvas);
        write_text_row(svg, row, runs);
    }
    _ = writeln!(svg, "    </g>");
}

fn collect_text_runs(buffer: &Buffer, row: u16, canvas: CanvasPalette) -> Vec<TextRun> {
    let area = buffer.area;
    let mut runs: Vec<TextRun> = Vec::new();
    let mut col = 0;
    while col < area.width {
        let cell = &buffer[(area.x + col, area.y + row)];
        let symbol = cell.symbol();
        if symbol.is_empty() || classify_vector_glyph(symbol).is_some() {
            col += 1;
            continue;
        }
        let cell_cols = u16::try_from(symbol.width()).unwrap_or(1).max(1);
        let style = RunStyle {
            fg: resolved_cell_fg(cell.fg, cell.bg, cell.modifier, canvas),
            modifier: cell.modifier
                & (Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED | Modifier::DIM),
        };
        if let Some(last) = runs.last_mut()
            && last.style == style
            && last.start_col + last.cols == col
        {
            last.text.push_str(symbol);
            last.cols += cell_cols;
        } else {
            runs.push(TextRun {
                start_col: col,
                cols: cell_cols,
                style,
                text: symbol.to_owned(),
            });
        }
        col += cell_cols;
    }
    runs
}

fn write_text_row(svg: &mut String, row: u16, runs: Vec<TextRun>) {
    let has_visible_text = runs.iter().any(|run| {
        !run.text.trim().is_empty() || run.style.modifier.contains(Modifier::UNDERLINED)
    });
    if !has_visible_text {
        return;
    }

    let y = TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H + BASELINE_OFFSET;
    _ = write!(svg, r#"      <text y="{y}" xml:space="preserve">"#);
    for run in runs {
        if run.text.trim().is_empty() && !run.style.modifier.contains(Modifier::UNDERLINED) {
            continue;
        }
        let fg = run.style.fg;
        let run_x = f64::from(run.start_col).mul_add(CELL_W, f64::from(PAD_X));
        _ = write!(svg, r#"<tspan x="{run_x:.1}""#);
        if run.cols > 1 {
            let run_w = f64::from(run.cols) * CELL_W;
            _ = write!(svg, r#" textLength="{run_w:.1}" lengthAdjust="spacing""#);
        }
        _ = write!(svg, r#" fill="{fg}""#);
        if run.style.modifier.contains(Modifier::BOLD) {
            _ = write!(svg, r#" font-weight="bold""#);
        }
        if run.style.modifier.contains(Modifier::ITALIC) {
            _ = write!(svg, r#" font-style="italic""#);
        }
        if run.style.modifier.contains(Modifier::UNDERLINED) {
            _ = write!(svg, r#" text-decoration="underline""#);
        }
        if run.style.modifier.contains(Modifier::DIM) {
            _ = write!(svg, r#" fill-opacity="0.6""#);
        }
        let escaped = escape_xml(&run.text);
        _ = write!(svg, ">{escaped}</tspan>");
    }
    _ = writeln!(svg, "</text>");
}

fn resolve_color(color: Color, default_hex: &str) -> String {
    match color {
        Color::Reset => default_hex.to_owned(),
        Color::Black => ANSI_16[0].to_owned(),
        Color::Red => ANSI_16[1].to_owned(),
        Color::Green => ANSI_16[2].to_owned(),
        Color::Yellow => ANSI_16[3].to_owned(),
        Color::Blue => ANSI_16[4].to_owned(),
        Color::Magenta => ANSI_16[5].to_owned(),
        Color::Cyan => ANSI_16[6].to_owned(),
        Color::Gray => ANSI_16[7].to_owned(),
        Color::DarkGray => ANSI_16[8].to_owned(),
        Color::LightRed => ANSI_16[9].to_owned(),
        Color::LightGreen => ANSI_16[10].to_owned(),
        Color::LightYellow => ANSI_16[11].to_owned(),
        Color::LightBlue => ANSI_16[12].to_owned(),
        Color::LightMagenta => ANSI_16[13].to_owned(),
        Color::LightCyan => ANSI_16[14].to_owned(),
        Color::White => ANSI_16[15].to_owned(),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Indexed(idx) => resolve_indexed_color(idx),
    }
}

fn resolve_indexed_color(idx: u8) -> String {
    match idx {
        0..=15 => ANSI_16[usize::from(idx)].to_owned(),
        16..=231 => {
            let offset = idx - 16;
            let r = cube_component(offset / 36);
            let g = cube_component((offset % 36) / 6);
            let b = cube_component(offset % 6);
            format!("#{r:02x}{g:02x}{b:02x}")
        }
        232..=255 => {
            let level = 8 + (idx - 232) * 10;
            format!("#{level:02x}{level:02x}{level:02x}")
        }
    }
}

const fn cube_component(step: u8) -> u8 {
    if step == 0 { 0 } else { 55 + step * 40 }
}

fn resolved_cell_fg(fg: Color, bg: Color, modifier: Modifier, canvas: CanvasPalette) -> String {
    if modifier.contains(Modifier::REVERSED) {
        resolve_color(bg, canvas.bg)
    } else {
        resolve_color(fg, canvas.fg)
    }
}

fn resolved_cell_bg(fg: Color, bg: Color, modifier: Modifier, canvas: CanvasPalette) -> String {
    if modifier.contains(Modifier::REVERSED) {
        resolve_color(fg, canvas.fg)
    } else {
        resolve_color(bg, canvas.bg)
    }
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier, Style};

    use super::{CanvasPalette, SvgOptions, render_buffer_to_svg};

    const TEST_CANVAS: CanvasPalette = CanvasPalette {
        bg: "#141218",
        fg: "#e6e0e9",
        chrome_bg: "#1d1b20",
        border: "#49454f",
        title_fg: "#cac4d0",
    };

    #[test]
    fn renders_box_drawing_as_vectors_and_text_as_tspans() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 2));
        let border_style = Style::default().fg(Color::Rgb(0x49, 0x45, 0x4f));
        buf.set_string(0, 0, "┌───┐", border_style);
        buf.set_string(0, 1, "│", border_style);
        buf.set_string(1, 1, "ok", Style::default().add_modifier(Modifier::BOLD));
        buf.set_string(4, 1, "│", border_style);

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "demo".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert!(svg.contains(r#"aria-label="demo""#));
        assert!(svg.contains(r##"fill="#49454f""##));
        assert!(svg.contains(r#"font-weight="bold">ok</tspan>"#));
        assert!(!svg.contains("┌"));
        assert!(!svg.contains("│"));
    }

    #[test]
    fn renders_all_vector_glyphs_and_dim_modifier() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 1));
        let dim_style = Style::default()
            .fg(Color::Rgb(0xaa, 0xbb, 0xcc))
            .add_modifier(Modifier::DIM);
        buf.set_string(0, 0, "│─┌┐└┘├┤┬┴┼▎", dim_style);

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "glyphs".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert!(svg.contains(r##"fill="#aabbcc" fill-opacity="0.6""##));
        for glyph in ["│", "─", "┌", "┐", "└", "┘", "├", "┤", "┬", "┴", "┼", "▎"]
        {
            assert!(!svg.contains(glyph), "glyph `{glyph}` should be vectorized");
        }
    }

    #[test]
    fn renders_merged_backgrounds_reversed_modifiers_and_underlined_spaces() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 2));
        let bg_style = Style::default().bg(Color::Rgb(0x22, 0x33, 0x44));
        buf.set_string(0, 0, "ab", bg_style);
        buf.set_string(
            2,
            0,
            "rev",
            Style::default()
                .fg(Color::Rgb(0x11, 0x22, 0x33))
                .bg(Color::Rgb(0xee, 0xff, 0x00))
                .add_modifier(Modifier::REVERSED),
        );
        buf.set_string(0, 1, "it", Style::default().add_modifier(Modifier::ITALIC));
        buf.set_string(
            2,
            1,
            "  ",
            Style::default().add_modifier(Modifier::UNDERLINED),
        );
        buf.set_string(4, 1, "dm", Style::default().add_modifier(Modifier::DIM));

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "styles".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        // Two adjacent cells with the same bg merge into one 15.6px rect.
        assert!(svg.contains(r##"width="15.6" height="18" fill="#223344""##));
        // REVERSED swaps fg and bg.
        assert!(svg.contains(r##"fill="#112233""##));
        assert!(svg.contains(r##"fill="#eeff00">rev</tspan>"##));
        assert!(svg.contains(r#"font-style="italic">it</tspan>"#));
        assert!(svg.contains(r#"text-decoration="underline">  </tspan>"#));
        assert!(svg.contains(r#"fill-opacity="0.6">dm</tspan>"#));
    }

    #[test]
    fn resolves_named_ansi_and_indexed_colors() {
        let colors = [
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
            Color::Indexed(1),
            Color::Indexed(16),
            Color::Indexed(196),
            Color::Indexed(232),
            Color::Indexed(255),
        ];
        let width = u16::try_from(colors.len()).expect("color list fits in u16");
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        for (idx, color) in colors.into_iter().enumerate() {
            let col = u16::try_from(idx).expect("index fits in u16");
            buf.set_string(col, 0, "x", Style::default().fg(color));
        }

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "colors".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert!(svg.contains(r##"fill="#e06c75""##));
        assert!(svg.contains(r##"fill="#000000""##));
        assert!(svg.contains(r##"fill="#ff0000""##));
        assert!(svg.contains(r##"fill="#080808""##));
        assert!(svg.contains(r##"fill="#eeeeee""##));
    }

    #[test]
    fn escapes_xml_and_handles_wide_characters() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 9, 1));
        buf.set_string(0, 0, r#"<&>"'界a"#, Style::default());
        buf[(8, 0)].set_symbol("");

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: r#"A & B <C> "D" 'E'"#.to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert!(svg.contains(r#"aria-label="A &amp; B &lt;C&gt; &quot;D&quot; &#39;E&#39;""#));
        assert!(svg.contains("&lt;&amp;&gt;&quot;&#39;界a</tspan>"));
    }

    #[test]
    fn anchors_every_tspan_to_cell_grid_and_sets_text_length_on_multi_col_runs() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 1));
        buf.set_string(0, 0, "see ", Style::default());
        buf.set_string(
            4,
            0,
            "code",
            Style::default().fg(Color::Rgb(0x88, 0xaa, 0xff)),
        );
        buf.set_string(8, 0, ".", Style::default().add_modifier(Modifier::BOLD));
        // Columns 9..11 are default-styled spaces (skipped whitespace-only run).
        buf.set_string(
            11,
            0,
            "gap",
            Style::default().fg(Color::Rgb(0xff, 0x88, 0x44)),
        );
        // Column 14 is a box-drawing vector glyph.
        buf.set_string(14, 0, "│", Style::default());
        buf.set_string(15, 0, "end", Style::default());

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "tspan-spacing".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        // Every run anchors to its cell column, and multi-column runs set textLength.
        assert!(svg.contains(
            r##"<tspan x="16.0" textLength="31.2" lengthAdjust="spacing" fill="#e6e0e9">see </tspan><tspan x="47.2" textLength="31.2" lengthAdjust="spacing" fill="#88aaff">code</tspan><tspan x="78.4" fill="#e6e0e9" font-weight="bold">.</tspan>"##
        ));
        // Run after skipped whitespace-only run emits x (16.0 + 11 * 7.8 = 101.8).
        assert!(svg.contains(
            r##"<tspan x="101.8" textLength="23.4" lengthAdjust="spacing" fill="#ff8844">gap</tspan>"##
        ));
        // Run after vector glyph emits x (16.0 + 15 * 7.8 = 133.0) and spans columns 15..20 (39.0).
        assert!(svg.contains(
            r##"<tspan x="133.0" textLength="39.0" lengthAdjust="spacing" fill="#e6e0e9">end"##
        ));
    }

    #[test]
    fn renders_underlined_spaces_only_row() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
        buf.set_string(
            1,
            0,
            "   ",
            Style::default().add_modifier(Modifier::UNDERLINED),
        );

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "underlined-spaces".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert!(svg.contains(r#"text-decoration="underline">   </tspan>"#));
    }

    #[test]
    fn renders_powerline_and_pill_caps_as_vectors() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        let style = Style::default().fg(Color::Rgb(0xb4, 0xbe, 0xfe));
        buf.set_string(0, 0, "\u{e0b0}\u{e0b2}\u{e0b4}\u{e0b6}", style);

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "powerline-pill-caps".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert_eq!(svg.matches("<path ").count(), 4);
        assert!(svg.contains(
            r##"<path d="M 15.50 46.00 L 16.00 46.00 L 23.80 55.00 L 16.00 64.00 L 15.50 64.00 Z" fill="#b4befe"/>"##
        ));
        assert!(svg.contains(
            r##"<path d="M 32.10 46.00 L 31.60 46.00 L 23.80 55.00 L 31.60 64.00 L 32.10 64.00 Z" fill="#b4befe"/>"##
        ));
        assert!(svg.contains(r##"fill="#b4befe""##));
        for glyph in ["\u{e0b0}", "\u{e0b2}", "\u{e0b4}", "\u{e0b6}"] {
            assert!(!svg.contains(glyph), "glyph `{glyph}` should be vectorized");
        }
    }

    #[test]
    fn renders_pill_caps_as_overlapping_vector_paths() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        let cap_style = Style::default().fg(Color::Rgb(0xb4, 0xbe, 0xfe));
        let body_style = Style::default()
            .fg(Color::Rgb(0x1e, 0x1e, 0x2e))
            .bg(Color::Rgb(0xb4, 0xbe, 0xfe));
        buf.set_string(0, 0, "\u{e0b6}", cap_style);
        buf.set_string(1, 0, "ok", body_style);
        buf.set_string(3, 0, "\u{e0b4}", cap_style);

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "pill-caps".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert_eq!(svg.matches("<path ").count(), 2);
        assert!(svg.contains(
            r##"<path d="M 24.30 46.00 L 23.80 46.00 A 7.80 9.00 0 0 0 23.80 64.00 L 24.30 64.00 Z" fill="#b4befe"/>"##
        ));
        assert!(svg.contains(
            r##"<path d="M 38.90 46.00 L 39.40 46.00 A 7.80 9.00 0 0 1 39.40 64.00 L 38.90 64.00 Z" fill="#b4befe"/>"##
        ));
        assert!(!svg.contains('\u{e0b6}'));
        assert!(!svg.contains('\u{e0b4}'));
    }

    #[test]
    fn coalesces_horizontal_and_vertical_box_runs_into_single_segments() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 3));
        let border = Style::default().fg(Color::Rgb(0x72, 0x87, 0xfd));
        buf.set_string(0, 0, "┌───┐", border);
        buf.set_string(0, 1, "│", border);
        buf.set_string(4, 1, "│", border);
        buf.set_string(0, 2, "└───┘", border);

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "coalesced-box".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        // Top and bottom borders each coalesce into one horizontal rect (width = 4 * 7.8 + 1.2 = 32.40).
        assert_eq!(
            svg.matches(r##"width="32.40" height="1.20" fill="#7287fd"/>"##)
                .count(),
            2
        );
        // Left and right borders each coalesce into one vertical rect (height = 2 * 18 + 1.2 = 37.20).
        assert_eq!(
            svg.matches(r##"width="1.20" height="37.20" fill="#7287fd"/>"##)
                .count(),
            2
        );
    }

    #[test]
    fn renders_rounded_box_corners_as_vector_paths() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
        let style = Style::default().fg(Color::Rgb(0xb4, 0xbe, 0xfe));
        buf.set_string(0, 0, "╭──╮", style);
        buf.set_string(0, 1, "╰──╯", style.add_modifier(Modifier::DIM));

        let svg = render_buffer_to_svg(
            &buf,
            &SvgOptions {
                title: "rounded-box".to_owned(),
                canvas: TEST_CANVAS,
            },
        );

        assert_eq!(svg.matches("<path ").count(), 4);
        assert!(svg.contains(r##"stroke="#b4befe" stroke-width="1.20"/>"##));
        assert!(svg.contains(r##"stroke="#b4befe" stroke-width="1.20" stroke-opacity="0.6"/>"##));
        for glyph in ["╭", "╮", "╰", "╯", "─"] {
            assert!(!svg.contains(glyph), "glyph `{glyph}` should be vectorized");
        }
    }
}
