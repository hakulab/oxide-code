//! Pre-sorted Model and Tool breakdown tables with progressive-enhancement sort hooks.

use maud::{Html, html};

use crate::db::{CostCoverage, ModelUsageSummary, ToolUsageSummary, UsageSummary};
use crate::format::{
    format_bytes, format_cost_coverage, format_duration_ms, format_int, format_opt, format_pct,
    format_tokens, format_tps,
};
use crate::metrics::{i64_to_f64, summarize_tools};

struct ColumnSpec {
    label: &'static str,
    sort_type: &'static str,
    num: bool,
    default_sort: Option<&'static str>,
}

struct SortableCell {
    display: String,
    sort_value: Option<String>,
    mono: bool,
}

struct SortableTable<'a> {
    heading_id: &'static str,
    title: &'static str,
    caption: &'static str,
    empty_text: &'static str,
    columns: &'a [ColumnSpec],
    rows: &'a [Vec<SortableCell>],
    footer: &'a [String],
}

const MODEL_COLUMNS: [ColumnSpec; 10] = [
    ColumnSpec {
        label: "Model",
        sort_type: "string",
        num: false,
        default_sort: None,
    },
    ColumnSpec {
        label: "Turns",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Errors",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Share (%)",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Total tokens",
        sort_type: "number",
        num: true,
        default_sort: Some("descending"),
    },
    ColumnSpec {
        label: "Cache hit (%)",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Avg latency",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Avg TTFT",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Output TPS",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Est. cost (USD)",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
];

const TOOL_COLUMNS: [ColumnSpec; 8] = [
    ColumnSpec {
        label: "Tool",
        sort_type: "string",
        num: false,
        default_sort: None,
    },
    ColumnSpec {
        label: "Calls",
        sort_type: "number",
        num: true,
        default_sort: Some("descending"),
    },
    ColumnSpec {
        label: "Share (%)",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Errors",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Error rate (%)",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Avg duration",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Max duration",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
    ColumnSpec {
        label: "Avg output",
        sort_type: "number",
        num: true,
        default_sort: None,
    },
];

pub(super) fn render_models_table(usage: &UsageSummary) -> Html {
    let mut sorted: Vec<&ModelUsageSummary> = usage.by_model.iter().collect();
    sorted.sort_by(|a, b| {
        b.total_tokens()
            .cmp(&a.total_tokens())
            .then_with(|| b.turns.cmp(&a.turns))
            .then_with(|| a.model.cmp(&b.model))
    });

    let rows: Vec<Vec<SortableCell>> = sorted
        .into_iter()
        .map(|model| {
            let total_tokens = model.total_tokens();
            vec![
                string_cell(&model.model),
                u64_cell(model.turns, format_int(model.turns)),
                u64_cell(model.error_turns, format_int(model.error_turns)),
                f64_cell(model.share_pct, format_pct(model.share_pct)),
                u64_cell(total_tokens, format_tokens(total_tokens)),
                opt_f64_cell(model.cache_hit_pct, format_pct),
                opt_f64_cell(model.avg_duration_ms, format_duration_ms),
                opt_f64_cell(model.avg_ttft_ms, format_duration_ms),
                opt_f64_cell(model.output_tps, format_tps),
                cost_coverage_cell(model.cost_coverage()),
            ]
        })
        .collect();

    let footer = [
        "Total".to_owned(),
        format_int(usage.turns),
        format_int(usage.error_turns),
        "100.0%".to_owned(),
        format_tokens(usage.total_tokens()),
        format_opt(usage.cache_hit_pct, format_pct),
        format_opt(usage.avg_duration_ms, format_duration_ms),
        format_opt(usage.avg_ttft_ms, format_duration_ms),
        format_opt(usage.output_tps, format_tps),
        format_cost_coverage(usage.cost_coverage()),
    ];

    render_sortable_table(&SortableTable {
        heading_id: "models-table-heading",
        title: "Model breakdown",
        caption: "Click any column header to sort models. Totals stay pinned in the footer.",
        empty_text: "No model usage recorded for this period. Run a session in oxide-code to collect metrics.",
        columns: &MODEL_COLUMNS,
        rows: &rows,
        footer: &footer,
    })
}

pub(super) fn render_tools_table(tools: &[ToolUsageSummary]) -> Html {
    let mut sorted: Vec<&ToolUsageSummary> = tools.iter().collect();
    sorted.sort_by(|a, b| {
        b.calls
            .cmp(&a.calls)
            .then_with(|| a.tool_name.cmp(&b.tool_name))
    });

    let rows: Vec<Vec<SortableCell>> = sorted
        .into_iter()
        .map(|tool| {
            vec![
                string_cell(&tool.tool_name),
                u64_cell(tool.calls, format_int(tool.calls)),
                f64_cell(tool.share_pct, format_pct(tool.share_pct)),
                u64_cell(tool.error_count, format_int(tool.error_count)),
                f64_cell(tool.error_pct, format_pct(tool.error_pct)),
                opt_f64_cell(tool.avg_duration_ms, format_duration_ms),
                opt_i64_cell(tool.max_duration_ms, |ms| {
                    format_duration_ms(i64_to_f64(ms))
                }),
                opt_f64_cell(tool.avg_output_bytes, format_bytes),
            ]
        })
        .collect();

    let totals = summarize_tools(tools);
    let footer = [
        "Total".to_owned(),
        format_int(totals.calls),
        "100.0%".to_owned(),
        format_int(totals.errors),
        format_opt(totals.error_pct, format_pct),
        format_opt(totals.avg_duration_ms, format_duration_ms),
        format_opt(totals.max_duration_ms, |ms| {
            format_duration_ms(i64_to_f64(ms))
        }),
        format_opt(totals.avg_output_bytes, format_bytes),
    ];

    render_sortable_table(&SortableTable {
        heading_id: "tools-table-heading",
        title: "Tool execution breakdown",
        caption: "Click any column header to sort tools. Weighted averages appear in the footer.",
        empty_text: "No tool calls recorded for this period. Tool metrics appear after PostToolUse events.",
        columns: &TOOL_COLUMNS,
        rows: &rows,
        footer: &footer,
    })
}

fn render_sortable_table(table: &SortableTable<'_>) -> Html {
    html! {
        section class="report-section" aria-labelledby=(table.heading_id) {
            h2 id=(table.heading_id) class="section-heading" { (table.title) }
            @if table.rows.is_empty() {
                div class="empty-state" { (table.empty_text) }
            } @else {
                p class="table-hint" { (table.caption) }
                div class="table-scroll"
                    tabindex="0"
                    role="region"
                    aria-labelledby=(table.heading_id) {
                    table class="data-table" data-sortable="" {
                        caption class="sr-only" { (table.title) ". " (table.caption) }
                        (render_table_head(table.columns))
                        (render_table_body(table.columns, table.rows))
                        (render_table_foot(table.columns, table.footer))
                    }
                }
            }
        }
    }
}

fn render_table_head(columns: &[ColumnSpec]) -> Html {
    html! {
        thead {
            tr {
                @for col in columns {
                    @let aria_sort = col.default_sort.unwrap_or("none");
                    @let indicator = match col.default_sort {
                        Some("ascending") => "^",
                        Some("descending") => "v",
                        _ => "",
                    };
                    th scope="col"
                        class=[col.num.then_some("num")]
                        data-sort-type=(col.sort_type)
                        aria-sort=(aria_sort) {
                        button type="button" class="sort-btn" {
                            span { (col.label) }
                            span class="sort-indicator" aria-hidden="true" { (indicator) }
                        }
                    }
                }
            }
        }
    }
}

fn render_table_body(columns: &[ColumnSpec], rows: &[Vec<SortableCell>]) -> Html {
    html! {
        tbody {
            @for row in rows {
                tr {
                    @for (idx, (col, cell)) in columns.iter().zip(row.iter()).enumerate() {
                        @let cls = match (col.num, cell.mono) {
                            (true, true) => Some("num font-mono"),
                            (true, false) => Some("num"),
                            (false, true) => Some("font-mono"),
                            (false, false) => None,
                        };
                        @if idx == 0 {
                            th scope="row"
                                class=[cls]
                                data-sort-value=[cell.sort_value.as_deref()] {
                                (cell.display)
                            }
                        } @else {
                            td class=[cls] data-sort-value=[cell.sort_value.as_deref()] {
                                (cell.display)
                            }
                        }
                    }
                }
            }
        }
    }
}

fn render_table_foot(columns: &[ColumnSpec], footer: &[String]) -> Html {
    html! {
        tfoot {
            tr {
                @for (idx, (col, text)) in columns.iter().zip(footer.iter()).enumerate() {
                    @if idx == 0 {
                        th scope="row" class=[col.num.then_some("num")] { (text) }
                    } @else {
                        td class=[col.num.then_some("num")] { (text) }
                    }
                }
            }
        }
    }
}

fn string_cell(value: &str) -> SortableCell {
    SortableCell {
        display: value.to_owned(),
        sort_value: Some(value.to_owned()),
        mono: true,
    }
}

fn u64_cell(value: u64, display: String) -> SortableCell {
    SortableCell {
        display,
        sort_value: Some(value.to_string()),
        mono: false,
    }
}

fn f64_cell(value: f64, display: String) -> SortableCell {
    SortableCell {
        display,
        sort_value: value.is_finite().then(|| value.to_string()),
        mono: false,
    }
}

fn opt_f64_cell(value: Option<f64>, format: fn(f64) -> String) -> SortableCell {
    SortableCell {
        display: format_opt(value, format),
        sort_value: value.filter(|v| v.is_finite()).map(|v| v.to_string()),
        mono: false,
    }
}

fn opt_i64_cell(value: Option<i64>, format: fn(i64) -> String) -> SortableCell {
    SortableCell {
        display: format_opt(value, format),
        sort_value: value.map(|v| v.to_string()),
        mono: false,
    }
}

fn cost_coverage_cell(coverage: CostCoverage) -> SortableCell {
    let sort_value = match coverage {
        CostCoverage::None | CostCoverage::Partial { cost_micros: 0, .. } => None,
        CostCoverage::Partial { cost_micros, .. } | CostCoverage::Complete(cost_micros) => {
            Some(cost_micros.to_string())
        }
    };
    SortableCell {
        display: format_cost_coverage(coverage),
        sort_value,
        mono: false,
    }
}
