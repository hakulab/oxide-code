//! Wire-neutral declarative read-only views returned by plugin slash commands.

use serde::{Deserialize, Serialize};

use crate::tools::display::{MAX_SUMMARY_CHARS, sanitize_single_line_with_limit as sanitize_line};

/// Maximum number of tabs retained in a [`PluginView`] after clamping.
pub const MAX_VIEW_TABS: usize = 8;

/// Maximum number of top-level filters retained in a [`PluginView`] after clamping.
pub const MAX_VIEW_FILTERS: usize = 8;

/// Maximum number of content blocks retained per [`ViewTab`] after clamping.
pub const MAX_VIEW_BLOCKS: usize = 32;

/// Maximum number of items retained in a [`ViewBlock::KpiStrip`] after clamping.
pub const MAX_VIEW_KPI_ITEMS: usize = 8;

/// Maximum number of days retained in a [`ViewBlock::Heatmap`] after clamping.
pub const MAX_VIEW_HEATMAP_DAYS: usize = 366;

/// Maximum number of items retained in a [`ViewBlock::BarList`] after clamping.
pub const MAX_VIEW_BAR_ITEMS: usize = 32;

/// Maximum number of columns retained in a [`ViewBlock::Table`] after clamping.
pub const MAX_VIEW_TABLE_COLUMNS: usize = 16;

/// Maximum number of rows retained in a [`ViewBlock::Table`] after clamping.
pub const MAX_VIEW_TABLE_ROWS: usize = 200;

/// Maximum number of segments retained in a [`ViewBlock::Meter`] after clamping.
pub const MAX_VIEW_METER_SEGMENTS: usize = 16;

/// Maximum Unicode scalar values retained in single-line view labels and cells.
pub const MAX_VIEW_LABEL_CHARS: usize = MAX_SUMMARY_CHARS;

/// Maximum Unicode scalar values retained in [`ViewBlock::Notice`] text.
pub const MAX_VIEW_NOTICE_CHARS: usize = 1024;

/// Maximum intensity level for a [`HeatmapDay`] (`0..=4`).
pub const MAX_HEATMAP_LEVEL: u8 = 4;

/// Declarative, strictly read-only interactive view returned by a plugin slash command.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginView {
    /// Human-readable view title.
    pub title: String,
    /// Optional filter presets that re-invoke the command with [`ViewFilter::args`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<ViewFilter>,
    /// Identifier of the currently active filter, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_filter: Option<String>,
    /// Ordered content tabs rendered in the view.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<ViewTab>,
}

impl PluginView {
    /// Sanitizes text fields and clamps tabs, filters, blocks, rows, and numeric ranges.
    #[must_use]
    pub fn clamp(self) -> Self {
        let title = sanitize_line(&self.title, MAX_VIEW_LABEL_CHARS).unwrap_or_default();
        let filters: Vec<ViewFilter> = self
            .filters
            .iter()
            .take(MAX_VIEW_FILTERS)
            .filter_map(clamp_filter)
            .collect();
        let active_filter = self
            .active_filter
            .as_deref()
            .and_then(|id| sanitize_line(id, MAX_VIEW_LABEL_CHARS));
        let tabs: Vec<ViewTab> = self
            .tabs
            .into_iter()
            .take(MAX_VIEW_TABS)
            .filter_map(clamp_tab)
            .collect();
        Self {
            title,
            filters,
            active_filter,
            tabs,
        }
    }
}

/// Interactive filter preset shown in a [`PluginView`] header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewFilter {
    /// Stable filter identifier.
    pub id: String,
    /// Short display label for the filter.
    pub label: String,
    /// Raw command argument string passed to `command/invoke` when selected.
    pub args: String,
}

/// A single tab inside a [`PluginView`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewTab {
    /// Stable tab identifier.
    pub id: String,
    /// Short display label for the tab.
    pub label: String,
    /// Optional secondary scope label (for example `"Last 7 days"` or `"Current session"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    /// Whether top-level view filters apply to this tab.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub filterable: bool,
    /// Ordered content blocks rendered inside this tab.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<ViewBlock>,
}

/// Single key performance indicator inside [`ViewBlock::KpiStrip`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KpiItem {
    /// Metric name.
    pub label: String,
    /// Formatted primary metric value.
    pub value: String,
    /// Optional secondary caption or delta.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Single calendar day entry inside [`ViewBlock::Heatmap`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeatmapDay {
    /// ISO-8601 calendar date (`YYYY-MM-DD`).
    pub date: String,
    /// Raw metric value for this day.
    pub value: u64,
    /// Quantized visual intensity level (`0..=4`).
    pub level: u8,
}

/// Single horizontal bar entry inside [`ViewBlock::BarList`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BarItem {
    /// Row label.
    pub label: String,
    /// Formatted value shown alongside the bar.
    pub value_label: String,
    /// Normalized fill ratio in `0.0..=1.0`.
    pub share: f64,
    /// Optional secondary caption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Horizontal text alignment for a [`TableColumn`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnAlign {
    /// Left-align cell text.
    #[default]
    Left,
    /// Right-align cell text (typically numeric columns).
    Right,
}

/// Column declaration for [`ViewBlock::Table`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableColumn {
    /// Column header label.
    pub header: String,
    /// Cell alignment (defaults to [`ColumnAlign::Left`]).
    #[serde(default)]
    pub align: ColumnAlign,
    /// Drop priority (`0` is kept, and higher values drop first on narrow viewports).
    #[serde(default)]
    pub priority: u8,
}

/// Overall health status for [`ViewBlock::Meter`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterStatus {
    /// Utilization is within normal bounds.
    #[default]
    Healthy,
    /// Utilization is elevated.
    Caution,
    /// Utilization is approaching or past the threshold.
    NearLimit,
}

/// Semantic color tone for a [`MeterSegment`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterTone {
    /// Primary foreground accent.
    #[default]
    Primary,
    /// Secondary highlight accent.
    Accent,
    /// Positive / healthy tone.
    Success,
    /// Caution / warning tone.
    Warning,
    /// Error / critical tone.
    Error,
    /// Subdued / low-emphasis tone.
    Muted,
}

/// A single proportional segment inside [`ViewBlock::Meter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeterSegment {
    /// Segment label.
    pub label: String,
    /// Segment magnitude in the meter's unit.
    pub value: u64,
    /// Optional secondary detail caption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Semantic color tone (defaults to [`MeterTone::Primary`]).
    #[serde(default)]
    pub tone: MeterTone,
}

/// Severity tone for [`ViewBlock::Notice`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeTone {
    /// Informational callout.
    #[default]
    Info,
    /// Actionable tip or suggestion.
    Tip,
    /// Warning callout.
    Warning,
}

/// Declarative content block rendered inside a [`ViewTab`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewBlock {
    /// Horizontal strip of key performance indicators.
    KpiStrip {
        /// Ordered KPI cards.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        items: Vec<KpiItem>,
    },
    /// Calendar activity heatmap.
    Heatmap {
        /// Section heading.
        title: String,
        /// Optional subtitle or summary caption.
        #[serde(skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        /// Daily activity entries.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        days: Vec<HeatmapDay>,
        /// Unit label describing `value` (for example `"tokens"` or `"turns"`).
        metric_label: String,
    },
    /// Ranked horizontal bar chart list.
    BarList {
        /// Section heading.
        title: String,
        /// Ordered bar entries.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        items: Vec<BarItem>,
    },
    /// Structured multi-column data table.
    Table {
        /// Optional table heading.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Column headers and layout metadata.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        columns: Vec<TableColumn>,
        /// Data rows (each row aligns positionally with `columns`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rows: Vec<Vec<String>>,
        /// Optional summary footer row.
        #[serde(skip_serializing_if = "Option::is_none")]
        footer: Option<Vec<String>>,
    },
    /// Segmented capacity or budget utilization meter.
    Meter {
        /// Section heading.
        title: String,
        /// Optional subtitle or summary caption.
        #[serde(skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        /// Total capacity in `unit`.
        total: u64,
        /// Currently used capacity in `unit`.
        used: u64,
        /// Unit label (for example `"tokens"`).
        unit: String,
        /// Optional threshold marker as a percentage (`0.0..=100.0`).
        #[serde(skip_serializing_if = "Option::is_none")]
        threshold_pct: Option<f64>,
        /// Overall health status.
        #[serde(default)]
        status: MeterStatus,
        /// Breakdown segments contributing to `used`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        segments: Vec<MeterSegment>,
    },
    /// Inline callout banner.
    Notice {
        /// Visual tone.
        #[serde(default)]
        tone: NoticeTone,
        /// Notice body text.
        text: String,
    },
}

fn clamp_filter(filter: &ViewFilter) -> Option<ViewFilter> {
    let id = sanitize_line(&filter.id, MAX_VIEW_LABEL_CHARS)?;
    let label = sanitize_line(&filter.label, MAX_VIEW_LABEL_CHARS)?;
    let args = sanitize_line(&filter.args, MAX_VIEW_LABEL_CHARS).unwrap_or_default();
    Some(ViewFilter { id, label, args })
}

fn clamp_tab(tab: ViewTab) -> Option<ViewTab> {
    let id = sanitize_line(&tab.id, MAX_VIEW_LABEL_CHARS)?;
    let label = sanitize_line(&tab.label, MAX_VIEW_LABEL_CHARS)?;
    let scope_label = tab
        .scope_label
        .as_deref()
        .and_then(|s| sanitize_line(s, MAX_VIEW_LABEL_CHARS));
    let blocks = tab
        .blocks
        .into_iter()
        .take(MAX_VIEW_BLOCKS)
        .map(clamp_block)
        .collect();
    Some(ViewTab {
        id,
        label,
        scope_label,
        filterable: tab.filterable,
        blocks,
    })
}

fn clamp_block(block: ViewBlock) -> ViewBlock {
    match block {
        ViewBlock::KpiStrip { items } => clamp_kpi_strip(items),
        ViewBlock::Heatmap {
            title,
            subtitle,
            days,
            metric_label,
        } => clamp_heatmap(&title, subtitle.as_deref(), days, &metric_label),
        ViewBlock::BarList { title, items } => clamp_bar_list(&title, items),
        ViewBlock::Table {
            title,
            columns,
            rows,
            footer,
        } => clamp_table(title.as_deref(), columns, rows, footer),
        ViewBlock::Meter {
            title,
            subtitle,
            total,
            used,
            unit,
            threshold_pct,
            status,
            segments,
        } => clamp_meter(
            &title,
            subtitle.as_deref(),
            total,
            used,
            &unit,
            threshold_pct,
            status,
            segments,
        ),
        ViewBlock::Notice { tone, text } => clamp_notice(tone, &text),
    }
}

fn clamp_kpi_strip(items: Vec<KpiItem>) -> ViewBlock {
    let items = items
        .into_iter()
        .take(MAX_VIEW_KPI_ITEMS)
        .filter_map(|item| {
            let label = sanitize_line(&item.label, MAX_VIEW_LABEL_CHARS)?;
            let value = sanitize_line(&item.value, MAX_VIEW_LABEL_CHARS).unwrap_or_default();
            let detail = item
                .detail
                .as_deref()
                .and_then(|s| sanitize_line(s, MAX_VIEW_LABEL_CHARS));
            Some(KpiItem {
                label,
                value,
                detail,
            })
        })
        .collect();
    ViewBlock::KpiStrip { items }
}

fn clamp_heatmap(
    title: &str,
    subtitle: Option<&str>,
    days: Vec<HeatmapDay>,
    metric_label: &str,
) -> ViewBlock {
    let days = days
        .into_iter()
        .take(MAX_VIEW_HEATMAP_DAYS)
        .filter_map(|day| {
            let date = sanitize_line(&day.date, MAX_VIEW_LABEL_CHARS)?;
            Some(HeatmapDay {
                date,
                value: day.value,
                level: day.level.min(MAX_HEATMAP_LEVEL),
            })
        })
        .collect();
    ViewBlock::Heatmap {
        title: sanitize_line(title, MAX_VIEW_LABEL_CHARS).unwrap_or_default(),
        subtitle: subtitle.and_then(|s| sanitize_line(s, MAX_VIEW_LABEL_CHARS)),
        days,
        metric_label: sanitize_line(metric_label, MAX_VIEW_LABEL_CHARS).unwrap_or_default(),
    }
}

fn clamp_bar_list(title: &str, items: Vec<BarItem>) -> ViewBlock {
    let items = items
        .into_iter()
        .take(MAX_VIEW_BAR_ITEMS)
        .filter_map(|item| {
            let label = sanitize_line(&item.label, MAX_VIEW_LABEL_CHARS)?;
            let value_label =
                sanitize_line(&item.value_label, MAX_VIEW_LABEL_CHARS).unwrap_or_default();
            let share = if item.share.is_finite() {
                item.share.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let detail = item
                .detail
                .as_deref()
                .and_then(|s| sanitize_line(s, MAX_VIEW_LABEL_CHARS));
            Some(BarItem {
                label,
                value_label,
                share,
                detail,
            })
        })
        .collect();
    ViewBlock::BarList {
        title: sanitize_line(title, MAX_VIEW_LABEL_CHARS).unwrap_or_default(),
        items,
    }
}

fn clamp_table(
    title: Option<&str>,
    columns: Vec<TableColumn>,
    rows: Vec<Vec<String>>,
    footer: Option<Vec<String>>,
) -> ViewBlock {
    let columns: Vec<TableColumn> = columns
        .into_iter()
        .take(MAX_VIEW_TABLE_COLUMNS)
        .map(|col| TableColumn {
            header: sanitize_line(&col.header, MAX_VIEW_LABEL_CHARS).unwrap_or_default(),
            align: col.align,
            priority: col.priority,
        })
        .collect();
    let max_cells = if columns.is_empty() {
        MAX_VIEW_TABLE_COLUMNS
    } else {
        columns.len()
    };
    let rows = rows
        .into_iter()
        .take(MAX_VIEW_TABLE_ROWS)
        .map(|row| {
            row.into_iter()
                .take(max_cells)
                .map(|cell| sanitize_line(&cell, MAX_VIEW_LABEL_CHARS).unwrap_or_default())
                .collect()
        })
        .collect();
    let footer = footer.map(|row| {
        row.into_iter()
            .take(max_cells)
            .map(|cell| sanitize_line(&cell, MAX_VIEW_LABEL_CHARS).unwrap_or_default())
            .collect()
    });
    ViewBlock::Table {
        title: title.and_then(|s| sanitize_line(s, MAX_VIEW_LABEL_CHARS)),
        columns,
        rows,
        footer,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors ViewBlock::Meter variant fields directly"
)]
fn clamp_meter(
    title: &str,
    subtitle: Option<&str>,
    total: u64,
    used: u64,
    unit: &str,
    threshold_pct: Option<f64>,
    status: MeterStatus,
    segments: Vec<MeterSegment>,
) -> ViewBlock {
    let threshold_pct = threshold_pct
        .filter(|pct| pct.is_finite())
        .map(|pct| pct.clamp(0.0, 100.0));
    let segments = segments
        .into_iter()
        .take(MAX_VIEW_METER_SEGMENTS)
        .filter_map(|seg| {
            let label = sanitize_line(&seg.label, MAX_VIEW_LABEL_CHARS)?;
            let detail = seg
                .detail
                .as_deref()
                .and_then(|s| sanitize_line(s, MAX_VIEW_LABEL_CHARS));
            Some(MeterSegment {
                label,
                value: seg.value,
                detail,
                tone: seg.tone,
            })
        })
        .collect();
    ViewBlock::Meter {
        title: sanitize_line(title, MAX_VIEW_LABEL_CHARS).unwrap_or_default(),
        subtitle: subtitle.and_then(|s| sanitize_line(s, MAX_VIEW_LABEL_CHARS)),
        total,
        used,
        unit: sanitize_line(unit, MAX_VIEW_LABEL_CHARS).unwrap_or_default(),
        threshold_pct,
        status,
        segments,
    }
}

fn clamp_notice(tone: NoticeTone, text: &str) -> ViewBlock {
    ViewBlock::Notice {
        tone,
        text: sanitize_line(text, MAX_VIEW_NOTICE_CHARS).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::TEST_MODEL;

    #[test]
    fn plugin_view_round_trips_all_block_variants_and_omits_defaults() {
        let view = PluginView {
            title: "Usage & Context".into(),
            filters: vec![ViewFilter {
                id: "week".into(),
                label: "7d".into(),
                args: "week".into(),
            }],
            active_filter: Some("week".into()),
            tabs: vec![ViewTab {
                id: "overview".into(),
                label: "Overview".into(),
                scope_label: Some("Last 7 days".into()),
                filterable: true,
                blocks: vec![
                    ViewBlock::KpiStrip {
                        items: vec![KpiItem {
                            label: "Turns".into(),
                            value: "42".into(),
                            detail: Some("+12%".into()),
                        }],
                    },
                    ViewBlock::Heatmap {
                        title: "Activity".into(),
                        subtitle: None,
                        days: vec![HeatmapDay {
                            date: "2026-12-01".into(),
                            value: 15_000,
                            level: 3,
                        }],
                        metric_label: "tokens".into(),
                    },
                    ViewBlock::BarList {
                        title: "Top Models".into(),
                        items: vec![BarItem {
                            label: TEST_MODEL.into(),
                            value_label: "120k".into(),
                            share: 0.75,
                            detail: Some("75%".into()),
                        }],
                    },
                    ViewBlock::Table {
                        title: Some("Models".into()),
                        columns: vec![
                            TableColumn {
                                header: "Model".into(),
                                align: ColumnAlign::Left,
                                priority: 0,
                            },
                            TableColumn {
                                header: "Turns".into(),
                                align: ColumnAlign::Right,
                                priority: 1,
                            },
                        ],
                        rows: vec![vec![TEST_MODEL.into(), "42".into()]],
                        footer: Some(vec!["Total".into(), "42".into()]),
                    },
                    ViewBlock::Meter {
                        title: "Context Window".into(),
                        subtitle: Some("200k limit".into()),
                        total: 200_000,
                        used: 80_000,
                        unit: "tokens".into(),
                        threshold_pct: Some(85.0),
                        status: MeterStatus::Healthy,
                        segments: vec![MeterSegment {
                            label: "System".into(),
                            value: 4_000,
                            detail: None,
                            tone: MeterTone::Muted,
                        }],
                    },
                    ViewBlock::Notice {
                        tone: NoticeTone::Tip,
                        text: "Run /compact to free context space.".into(),
                    },
                ],
            }],
        };

        let encoded = serde_json::to_value(&view).unwrap();
        let blocks = encoded["tabs"][0]["blocks"].as_array().unwrap();
        assert_eq!(blocks[0]["kind"], "kpi_strip");
        assert_eq!(blocks[1]["kind"], "heatmap");
        assert!(blocks[1].get("subtitle").is_none());
        assert_eq!(blocks[2]["kind"], "bar_list");
        assert_eq!(blocks[3]["kind"], "table");
        assert_eq!(blocks[4]["kind"], "meter");
        assert_eq!(blocks[5]["kind"], "notice");

        let decoded: PluginView = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, view);
    }

    #[test]
    fn plugin_view_clamp_enforces_header_table_and_notice_bounds() {
        let filters: Vec<ViewFilter> = (0..MAX_VIEW_FILTERS + 4)
            .map(|i| ViewFilter {
                id: format!(" f{i}\n "),
                label: format!("Filter\t{i}"),
                args: format!("arg{i}"),
            })
            .collect();
        let rows: Vec<Vec<String>> = (0..MAX_VIEW_TABLE_ROWS + 10)
            .map(|r| vec![format!("r{r}"), "extra".into(), "dropped".into()])
            .collect();

        let view = PluginView {
            title: format!("  {}\n", "T".repeat(MAX_VIEW_LABEL_CHARS + 20)),
            filters,
            active_filter: Some("   \t ".into()),
            tabs: vec![ViewTab {
                id: "main".into(),
                label: "Main".into(),
                scope_label: Some("  Scope\nLine ".into()),
                filterable: false,
                blocks: vec![
                    ViewBlock::Table {
                        title: None,
                        columns: vec![
                            TableColumn {
                                header: "A".into(),
                                align: ColumnAlign::Left,
                                priority: 0,
                            },
                            TableColumn {
                                header: "B".into(),
                                align: ColumnAlign::Right,
                                priority: 1,
                            },
                        ],
                        rows,
                        footer: Some(vec!["F1".into(), "F2".into(), "F3".into()]),
                    },
                    ViewBlock::Notice {
                        tone: NoticeTone::Warning,
                        text: "x".repeat(MAX_VIEW_NOTICE_CHARS + 50),
                    },
                ],
            }],
        }
        .clamp();

        assert_eq!(view.title.chars().count(), MAX_VIEW_LABEL_CHARS);
        assert!(view.title.ends_with("..."));
        assert_eq!(view.filters.len(), MAX_VIEW_FILTERS);
        assert_eq!(view.filters[0].id, "f0");
        assert_eq!(view.filters[0].label, "Filter 0");
        assert_eq!(view.active_filter, None);

        let tab = &view.tabs[0];
        assert_eq!(tab.scope_label.as_deref(), Some("Scope Line"));

        match &tab.blocks[0] {
            ViewBlock::Table { rows, footer, .. } => {
                assert_eq!(rows.len(), MAX_VIEW_TABLE_ROWS);
                assert_eq!(rows[0].len(), 2);
                assert_eq!(footer.as_ref().map(Vec::len), Some(2));
            }
            other => panic!("expected Table, got {other:?}"),
        }

        match &tab.blocks[1] {
            ViewBlock::Notice { text, .. } => {
                assert_eq!(text.chars().count(), MAX_VIEW_NOTICE_CHARS);
                assert!(text.ends_with("..."));
            }
            other => panic!("expected Notice, got {other:?}"),
        }
    }

    fn single_tab_view(title: impl Into<String>, blocks: Vec<ViewBlock>) -> PluginView {
        PluginView {
            title: title.into(),
            filters: Vec::new(),
            active_filter: None,
            tabs: vec![ViewTab {
                id: "main".into(),
                label: "Main".into(),
                scope_label: None,
                filterable: false,
                blocks,
            }],
        }
    }

    fn test_meter(title: &str, threshold_pct: Option<f64>) -> ViewBlock {
        ViewBlock::Meter {
            title: title.into(),
            subtitle: None,
            total: 100,
            used: 50,
            unit: "tokens".into(),
            threshold_pct,
            status: MeterStatus::Healthy,
            segments: Vec::new(),
        }
    }

    #[test]
    fn plugin_view_clamp_enforces_heatmap_bar_and_meter_bounds() {
        let days: Vec<HeatmapDay> = (0..MAX_VIEW_HEATMAP_DAYS + 5)
            .map(|d| HeatmapDay {
                date: format!("2026-01-{d:03}"),
                value: d as u64,
                level: 9,
            })
            .collect();
        let bar = |label: &str, share: f64| BarItem {
            label: label.into(),
            value_label: label.into(),
            share,
            detail: None,
        };

        let view = single_tab_view(
            "Metrics",
            vec![
                ViewBlock::Heatmap {
                    title: "Heat".into(),
                    subtitle: None,
                    days,
                    metric_label: "turns".into(),
                },
                ViewBlock::BarList {
                    title: "Bars".into(),
                    items: vec![
                        bar("high", 1.5),
                        bar("neg", -0.5),
                        bar("inf", f64::INFINITY),
                        bar("nan", f64::NAN),
                    ],
                },
                test_meter("High", Some(150.0)),
                test_meter("Nan", Some(f64::NAN)),
                test_meter("Neg", Some(-5.0)),
            ],
        )
        .clamp();

        let tab = &view.tabs[0];
        match &tab.blocks[0] {
            ViewBlock::Heatmap { days, .. } => {
                assert_eq!(days.len(), MAX_VIEW_HEATMAP_DAYS);
                assert_eq!(days[0].level, MAX_HEATMAP_LEVEL);
            }
            other => panic!("expected Heatmap, got {other:?}"),
        }
        match &tab.blocks[1] {
            ViewBlock::BarList { items, .. } => {
                let shares: Vec<f64> = items.iter().map(|i| i.share).collect();
                assert_eq!(shares, vec![1.0, 0.0, 0.0, 0.0]);
            }
            other => panic!("expected BarList, got {other:?}"),
        }
        let thresholds: Vec<Option<f64>> = tab.blocks[2..]
            .iter()
            .map(|b| match b {
                ViewBlock::Meter { threshold_pct, .. } => *threshold_pct,
                other => panic!("expected Meter, got {other:?}"),
            })
            .collect();
        assert_eq!(thresholds, vec![Some(100.0), None, Some(0.0)]);
    }

    #[test]
    fn plugin_view_clamp_drops_empty_items_and_truncates_multibyte() {
        let mut view = single_tab_view(
            "🦀".repeat(MAX_VIEW_LABEL_CHARS + 5),
            vec![
                ViewBlock::KpiStrip {
                    items: vec![
                        KpiItem {
                            label: " \t ".into(),
                            value: "dropped".into(),
                            detail: None,
                        },
                        KpiItem {
                            label: "Turns".into(),
                            value: "5".into(),
                            detail: None,
                        },
                    ],
                },
                ViewBlock::BarList {
                    title: "Bars".into(),
                    items: vec![BarItem {
                        label: "  ".into(),
                        value_label: "dropped".into(),
                        share: 0.5,
                        detail: None,
                    }],
                },
                ViewBlock::Meter {
                    title: "Ctx".into(),
                    subtitle: None,
                    total: 100,
                    used: 50,
                    unit: "tokens".into(),
                    threshold_pct: None,
                    status: MeterStatus::Healthy,
                    segments: vec![
                        MeterSegment {
                            label: "   ".into(),
                            value: 10,
                            detail: None,
                            tone: MeterTone::Muted,
                        },
                        MeterSegment {
                            label: "User".into(),
                            value: 40,
                            detail: None,
                            tone: MeterTone::Primary,
                        },
                    ],
                },
            ],
        );
        view.filters = vec![
            ViewFilter {
                id: "   ".into(),
                label: "Dropped".into(),
                args: "x".into(),
            },
            ViewFilter {
                id: "ok".into(),
                label: "Ok".into(),
                args: "ok".into(),
            },
        ];
        view.tabs.insert(
            0,
            ViewTab {
                id: "   ".into(),
                label: "Dropped Tab".into(),
                scope_label: None,
                filterable: false,
                blocks: Vec::new(),
            },
        );
        let view = view.clamp();

        assert_eq!(view.title.chars().count(), MAX_VIEW_LABEL_CHARS);
        assert!(view.title.ends_with("..."));
        assert!(
            view.title
                .starts_with(&"🦀".repeat(MAX_VIEW_LABEL_CHARS - 3))
        );
        assert_eq!(view.filters.len(), 1);
        assert_eq!(view.tabs.len(), 1);

        let tab = &view.tabs[0];
        match &tab.blocks[0] {
            ViewBlock::KpiStrip { items } => assert_eq!(items.len(), 1),
            other => panic!("expected KpiStrip, got {other:?}"),
        }
        match &tab.blocks[1] {
            ViewBlock::BarList { items, .. } => assert_eq!(items, &Vec::new()),
            other => panic!("expected BarList, got {other:?}"),
        }
        match &tab.blocks[2] {
            ViewBlock::Meter { segments, .. } => assert_eq!(segments.len(), 1),
            other => panic!("expected Meter, got {other:?}"),
        }
    }

    #[test]
    fn view_deserializes_minimal_defaults() {
        let minimal: PluginView = serde_json::from_value(json!({ "title": "Empty" })).unwrap();
        assert_eq!(minimal.title, "Empty");
        assert_eq!(minimal.filters, Vec::new());
        assert_eq!(minimal.active_filter, None);
        assert_eq!(minimal.tabs, Vec::new());
    }
}
