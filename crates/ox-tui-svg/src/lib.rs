//! Deterministic [`ratatui::buffer::Buffer`] to SVG terminal window renderer.
//!
//! Renders terminal cells onto a fixed monospace grid with crisp vector primitives for box-drawing
//! and vertical-bar glyphs so tables, borders, and gutters align cleanly across every SVG viewer.

mod color;
#[cfg(test)]
mod tests;
mod vector;

use std::fmt::Write as _;

use indoc::writedoc;
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr as _;

use self::color::{ResolvedColor, resolved_cell_bg, resolved_cell_fg};
use self::vector::{classify_vector_glyph, write_box_drawing};

pub(crate) const CELL_W: f64 = 8.0;
pub(crate) const CELL_H: u32 = 18;
pub(crate) const PAD_X: u32 = 16;
pub(crate) const PAD_Y: u32 = 12;
pub(crate) const TITLE_BAR_H: u32 = 34;

const FONT_SIZE: u32 = 13;
const BASELINE_OFFSET: u32 = 13;

const FONT_FAMILY: &str =
    "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, 'Liberation Mono', monospace";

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
    /// Optional visible terminal cursor position `(col, row)` rendered as a 2px vertical beam.
    pub cursor: Option<(u16, u16)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunStyle {
    fg: ResolvedColor,
    modifier: Modifier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextRun {
    start_col: u16,
    cols: u16,
    style: RunStyle,
    text: String,
}

/// Renders a Ratatui [`Buffer`] into a deterministic, self-contained SVG string.
#[must_use]
pub fn render_buffer_to_svg(buffer: &Buffer, options: &SvgOptions) -> String {
    let area = buffer.area;
    let width = f64::from(area.width).mul_add(CELL_W, f64::from(PAD_X * 2));
    let height = TITLE_BAR_H + u32::from(area.height) * CELL_H + PAD_Y * 2;
    let mut title = String::with_capacity(options.title.len());
    write_escaped_xml(&mut title, &options.title);
    let title_x = width / 2.0;
    let canvas = options.canvas;
    let bg_color = canvas.bg;
    let chrome_bg = canvas.chrome_bg;
    let border = canvas.border;
    let title_fg = canvas.title_fg;

    let estimated = 1024 + usize::from(area.width) * usize::from(area.height) * 16;
    let mut svg = String::with_capacity(estimated);
    _ = writedoc!(
        svg,
        r##"
        <svg
          xmlns="http://www.w3.org/2000/svg"
          width="{width:.1}"
          height="{height}"
          viewBox="0 0 {width:.1} {height}"
          role="img"
          aria-label="{title}"
        >
          <defs>
            <clipPath id="window-clip">
              <rect x="0" y="0" width="{width:.1}" height="{height}" rx="10" ry="10"/>
            </clipPath>
          </defs>
          <g clip-path="url(#window-clip)">
            <rect x="0" y="0" width="{width:.1}" height="{height}" fill="{bg_color}"/>
            <rect x="0" y="0" width="{width:.1}" height="{TITLE_BAR_H}" fill="{chrome_bg}"/>
            <line
              x1="0"
              y1="{TITLE_BAR_H}"
              x2="{width:.1}"
              y2="{TITLE_BAR_H}"
              stroke="{border}"
              stroke-width="1"
            />
            <circle cx="18" cy="17" r="5" fill="#ff5f56"/>
            <circle cx="34" cy="17" r="5" fill="#ffbd2e"/>
            <circle cx="50" cy="17" r="5" fill="#27c93f"/>
            <text
              x="{title_x:.1}"
              y="21"
              fill="{title_fg}"
              font-family="{FONT_FAMILY}"
              font-size="12"
              text-anchor="middle"
            >{title}</text>
        "##
    );

    write_background_fills(&mut svg, buffer, canvas);
    write_box_drawing(&mut svg, buffer, canvas);
    write_text_rows(&mut svg, buffer, canvas);
    write_cursor(&mut svg, buffer, canvas, options.cursor);

    let border_w = width - 1.0;
    let border_h = height - 1;
    _ = writedoc!(
        svg,
        r#"
          </g>
          <rect
            x="0.5"
            y="0.5"
            width="{border_w:.1}"
            height="{border_h}"
            rx="9.5"
            ry="9.5"
            fill="none"
            stroke="{border}"
            stroke-width="1"
          />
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
        if bg.as_str() == canvas.bg {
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
        svg.push('>');
        write_escaped_xml(svg, &run.text);
        svg.push_str("</tspan>");
    }
    _ = writeln!(svg, "</text>");
}

fn write_cursor(
    svg: &mut String,
    buffer: &Buffer,
    canvas: CanvasPalette,
    cursor: Option<(u16, u16)>,
) {
    let Some((col, row)) = cursor else {
        return;
    };
    if col >= buffer.area.width || row >= buffer.area.height {
        return;
    }

    let x = f64::from(col).mul_add(CELL_W, f64::from(PAD_X));
    let y = f64::from(TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H) + 1.0;
    let height = f64::from(CELL_H) - 2.0;
    let fg = canvas.fg;
    _ = writeln!(
        svg,
        r#"    <rect x="{x:.1}" y="{y:.1}" width="2" height="{height:.1}" fill="{fg}"/>"#
    );
}

fn write_escaped_xml(out: &mut String, input: &str) {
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
}
