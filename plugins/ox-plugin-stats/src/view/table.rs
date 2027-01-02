//! Responsive ANSI table layout and rendering for `/stats` tabs.

use ox_protocol::tui::{HitRegionAction, SurfaceHitRegion};
use ox_tui_ansi::render_widget_to_ansi;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table};
use unicode_width::UnicodeWidthStr as _;

use super::section_heading_line;
use super::theme::{Breakpoint, DrawCtx};

const TABLE_COL_GAP: u16 = 2;
const TABLE_MIN_COL_WIDTH: u16 = 4;

pub(super) type TableCol = (&'static str, Alignment, u8);

pub(super) type TableSwatch = Option<(&'static str, Style)>;

pub(super) struct TableSpec {
    pub(super) title: Option<&'static str>,
    pub(super) show_header: bool,
    pub(super) fill_width: bool,
    pub(super) columns: &'static [TableCol],
    pub(super) rows: Vec<Vec<String>>,
    pub(super) row_swatches: Vec<TableSwatch>,
    pub(super) footer: Option<Vec<String>>,
    pub(super) post_footer_rows: Vec<(Vec<String>, TableSwatch)>,
}

pub(super) fn table_height(spec: &TableSpec) -> u16 {
    let title_h = u16::from(spec.title.is_some());
    if spec.columns.is_empty() {
        return title_h;
    }
    title_h
        .saturating_add(u16::from(spec.show_header))
        .saturating_add(1)
        .saturating_add(u16::try_from(spec.rows.len().max(1)).unwrap_or(1))
        .saturating_add(if spec.footer.is_some() { 2 } else { 0 })
        .saturating_add(u16::try_from(spec.post_footer_rows.len()).unwrap_or(0))
}

pub(super) fn render_table_lines(spec: &TableSpec, width: u16, ctx: DrawCtx) -> Vec<String> {
    let height = table_height(spec);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        render_table_widget(frame, frame.area(), spec, ctx);
    })
}

pub(super) fn render_table_lines_with_regions(
    spec: &TableSpec,
    width: u16,
    ctx: DrawCtx,
    row_offset: u16,
    sort_keys: &[Option<&str>],
    range_arg: &str,
) -> (Vec<String>, Vec<SurfaceHitRegion>) {
    let height = table_height(spec);
    if width == 0 || height == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut regions = Vec::new();
    let lines = render_widget_to_ansi(width, height, |frame| {
        let layout = render_table_widget_with_layout(frame, frame.area(), spec, ctx);
        if spec.show_header {
            let header_row = row_offset.saturating_add(u16::from(spec.title.is_some()));
            let mut x = 0u16;
            for (pos, (&col_idx, &col_w)) in
                layout.visible.iter().zip(&layout.col_widths).enumerate()
            {
                if pos > 0 {
                    x = x.saturating_add(TABLE_COL_GAP);
                }
                if x >= width {
                    break;
                }
                let clamped_w = col_w.min(width.saturating_sub(x));
                if clamped_w > 0
                    && let Some(Some(sort_key)) = sort_keys.get(col_idx)
                {
                    regions.push(SurfaceHitRegion {
                        row: header_row,
                        col: x,
                        width: clamped_w,
                        height: 1,
                        action: HitRegionAction::Reinvoke {
                            args: format!("{range_arg} --sort {sort_key}"),
                        },
                    });
                }
                x = x.saturating_add(col_w);
            }
        }
    });
    (lines, regions)
}

pub(super) fn render_table_widget(
    frame: &mut Frame<'_>,
    area: Rect,
    spec: &TableSpec,
    ctx: DrawCtx,
) {
    _ = render_table_widget_with_layout(frame, area, spec, ctx);
}

struct TableColumnLayout {
    visible: Vec<usize>,
    col_widths: Vec<u16>,
}

fn render_table_widget_with_layout(
    frame: &mut Frame<'_>,
    area: Rect,
    spec: &TableSpec,
    ctx: DrawCtx,
) -> TableColumnLayout {
    let mut y = area.y;
    if let Some(title) = spec.title {
        frame.render_widget(
            Paragraph::new(section_heading_line(title, None, ctx)),
            Rect::new(area.x, y, area.width, 1),
        );
        y = y.saturating_add(1);
    }
    if spec.columns.is_empty() || y >= area.bottom() {
        return TableColumnLayout {
            visible: Vec::new(),
            col_widths: Vec::new(),
        };
    }

    let visible = visible_columns(spec, ctx);
    let col_widths = compute_table_widths(&visible, spec, area.width);
    let gap_total = TABLE_COL_GAP
        .saturating_mul(u16::try_from(col_widths.len().saturating_sub(1)).unwrap_or(0));
    let rule_w = col_widths
        .iter()
        .copied()
        .fold(0u16, u16::saturating_add)
        .saturating_add(gap_total)
        .min(area.width);
    let rule: String = std::iter::repeat_n(ctx.glyphs.rule_h, usize::from(rule_w)).collect();

    let constraints: Vec<Constraint> = col_widths.iter().map(|&w| Constraint::Length(w)).collect();
    let body_count = spec.rows.len();
    let rows = build_table_rows(&visible, spec, ctx);

    let mut table = Table::new(rows, &constraints).column_spacing(TABLE_COL_GAP);
    let top_rule_y = if spec.show_header {
        let header = visible
            .iter()
            .map(|&idx| {
                let (label, align, _) = spec.columns[idx];
                Cell::from(Line::styled(label, ctx.theme.muted).alignment(align))
            })
            .collect::<Vec<_>>();
        table = table.header(Row::new(header).bottom_margin(1));
        frame.render_widget(table, Rect::new(area.x, y, area.width, area.bottom() - y));
        y.saturating_add(1)
    } else {
        let table_y = y.saturating_add(1);
        if table_y < area.bottom() {
            frame.render_widget(
                table,
                Rect::new(area.x, table_y, area.width, area.bottom() - table_y),
            );
        }
        y
    };

    draw_table_rules(
        frame,
        area,
        top_rule_y,
        body_count,
        spec.footer.is_some(),
        &rule,
        ctx,
    );
    TableColumnLayout {
        visible,
        col_widths,
    }
}

fn visible_columns(spec: &TableSpec, ctx: DrawCtx) -> Vec<usize> {
    let max_priority = match ctx.breakpoint {
        Breakpoint::Wide => u8::MAX,
        Breakpoint::Medium => 2,
        Breakpoint::Narrow => 1,
    };
    spec.columns
        .iter()
        .enumerate()
        .filter(|(_, col)| col.2 <= max_priority)
        .map(|(idx, _)| idx)
        .collect()
}

fn build_table_rows<'a>(visible: &[usize], spec: &'a TableSpec, ctx: DrawCtx) -> Vec<Row<'a>> {
    let body_count = spec.rows.len();
    let mut rows: Vec<Row<'a>> = if spec.rows.is_empty() {
        vec![Row::new(vec![Cell::from(Line::styled(
            "No rows.",
            ctx.theme.muted,
        ))])]
    } else {
        spec.rows
            .iter()
            .enumerate()
            .map(|(i, vals)| {
                let swatch = spec.row_swatches.get(i).copied().flatten();
                let mut row = build_table_row(visible, spec.columns, vals, swatch, ctx.theme.fg);
                if spec.footer.is_some() && i + 1 == body_count {
                    row = row.bottom_margin(1);
                }
                row
            })
            .collect()
    };
    if let Some(footer_vals) = spec.footer.as_deref() {
        rows.push(build_table_row(
            visible,
            spec.columns,
            footer_vals,
            None,
            ctx.theme.fg.add_modifier(Modifier::BOLD),
        ));
    }
    for (vals, swatch) in &spec.post_footer_rows {
        rows.push(build_table_row(
            visible,
            spec.columns,
            vals,
            *swatch,
            ctx.theme.fg,
        ));
    }
    rows
}

fn draw_table_rules(
    frame: &mut Frame<'_>,
    area: Rect,
    top_rule_y: u16,
    body_count: usize,
    has_footer: bool,
    rule: &str,
    ctx: DrawCtx,
) {
    if top_rule_y < area.bottom() {
        frame.render_widget(
            Paragraph::new(Line::styled(rule, ctx.theme.table_border)),
            Rect::new(area.x, top_rule_y, area.width, 1),
        );
    }
    if has_footer {
        let bottom_rule_y = top_rule_y
            .saturating_add(1)
            .saturating_add(u16::try_from(body_count.max(1)).unwrap_or(1));
        if bottom_rule_y < area.bottom() {
            frame.render_widget(
                Paragraph::new(Line::styled(rule, ctx.theme.table_border)),
                Rect::new(area.x, bottom_rule_y, area.width, 1),
            );
        }
    }
}

fn build_table_row<'a>(
    visible: &[usize],
    columns: &[TableCol],
    values: &'a [String],
    swatch: TableSwatch,
    style: Style,
) -> Row<'a> {
    let cells = visible.iter().enumerate().map(|(pos, &col_idx)| {
        let text = values.get(col_idx).map_or("", String::as_str);
        if pos == 0
            && let Some((glyph, glyph_style)) = swatch
        {
            return Cell::from(Line::from(vec![
                Span::styled(glyph, glyph_style),
                Span::raw(" "),
                Span::styled(text, style),
            ]));
        }
        Cell::from(Line::styled(text, style).alignment(columns[col_idx].1))
    });
    Row::new(cells)
}

fn compute_table_widths(visible: &[usize], spec: &TableSpec, max_width: u16) -> Vec<u16> {
    let mut widths: Vec<usize> = visible
        .iter()
        .enumerate()
        .map(|(pos, &idx)| {
            let mut w = spec.columns[idx].0.width();
            for (row_idx, row) in spec.rows.iter().enumerate() {
                if let Some(cell) = row.get(idx) {
                    let row_extra = if pos == 0
                        && spec.row_swatches.get(row_idx).copied().flatten().is_some()
                    {
                        2
                    } else {
                        0
                    };
                    w = w.max(cell.width() + row_extra);
                }
            }
            if let Some(cell) = spec.footer.as_deref().and_then(|f| f.get(idx)) {
                w = w.max(cell.width());
            }
            for (row, swatch) in &spec.post_footer_rows {
                if let Some(cell) = row.get(idx) {
                    let row_extra = if pos == 0 && swatch.is_some() { 2 } else { 0 };
                    w = w.max(cell.width() + row_extra);
                }
            }
            w.max(1)
        })
        .collect();

    let budget = usize::from(max_width)
        .saturating_sub(usize::from(TABLE_COL_GAP) * widths.len().saturating_sub(1));
    let mut total: usize = widths.iter().sum();
    let min_col = usize::from(TABLE_MIN_COL_WIDTH);

    while total > budget {
        let Some((idx, &widest)) = widths.iter().enumerate().max_by_key(|&(_, w)| *w) else {
            break;
        };
        if widest <= 1 {
            break;
        }
        let shrink = if widest <= min_col {
            1
        } else {
            (total - budget).min(widest - min_col).max(1)
        };
        widths[idx] -= shrink;
        total -= shrink;
    }

    if spec.fill_width
        && widths.len() >= 2
        && total < budget
        && let Some(last) = widths.last_mut()
    {
        *last += budget - total;
    }

    widths
        .into_iter()
        .map(|w| u16::try_from(w).unwrap_or(u16::MAX))
        .collect()
}
