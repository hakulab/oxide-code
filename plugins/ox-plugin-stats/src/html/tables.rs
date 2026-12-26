//! Pre-sorted Model, Provider, Project, Subagent, and Tool breakdown tables with
//! progressive-enhancement sort hooks.

use maud::{Html, html};

use crate::db::{
    AgentProfileUsageSummary, CostCoverage, ModelUsageSummary, ProjectUsageSummary,
    ProviderUsageSummary, SubagentBucket, SubagentSummary, ToolUsageSummary, UsageSummary,
};
use crate::format::{
    EMPTY_METRIC, format_active_duration_ms, format_bytes, format_cost_coverage,
    format_duration_ms, format_int, format_opt, format_pct, format_tokens, format_tps,
    shorten_project_labels,
};
use crate::metrics::{i64_to_f64, ratio_pct, summarize_tools};

struct ColumnSpec {
    label: &'static str,
    sort_type: &'static str,
    num: bool,
    default_sort: Option<&'static str>,
}

struct SortableCell {
    display: String,
    sort_value: Option<String>,
    title: Option<String>,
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

const PROVIDER_COLUMNS: [ColumnSpec; 9] = [
    ColumnSpec {
        label: "Provider",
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

const PROJECT_COLUMNS: [ColumnSpec; 9] = [
    ColumnSpec {
        label: "Project",
        sort_type: "string",
        num: false,
        default_sort: None,
    },
    ColumnSpec {
        label: "Sessions",
        sort_type: "number",
        num: true,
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
        label: "Active time",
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

const SUBAGENT_PROFILE_COLUMNS: [ColumnSpec; 8] = [
    ColumnSpec {
        label: "Profile",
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
        label: "Active time",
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

pub(super) fn render_providers_table(
    providers: &[ProviderUsageSummary],
    usage: &UsageSummary,
) -> Html {
    let mut sorted: Vec<&ProviderUsageSummary> = providers.iter().collect();
    sorted.sort_by(|a, b| {
        b.total_tokens()
            .cmp(&a.total_tokens())
            .then_with(|| b.turns.cmp(&a.turns))
            .then_with(|| a.provider.cmp(&b.provider))
    });

    let rows: Vec<Vec<SortableCell>> = sorted
        .into_iter()
        .map(|provider| {
            let total_tokens = provider.total_tokens();
            vec![
                string_cell(&provider.provider),
                u64_cell(provider.turns, format_int(provider.turns)),
                u64_cell(provider.error_turns, format_int(provider.error_turns)),
                f64_cell(provider.share_pct, format_pct(provider.share_pct)),
                u64_cell(total_tokens, format_tokens(total_tokens)),
                opt_f64_cell(provider.cache_hit_pct, format_pct),
                opt_f64_cell(provider.avg_duration_ms, format_duration_ms),
                opt_f64_cell(provider.output_tps, format_tps),
                cost_coverage_cell(provider.cost_coverage()),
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
        format_opt(usage.output_tps, format_tps),
        format_cost_coverage(usage.cost_coverage()),
    ];

    render_sortable_table(&SortableTable {
        heading_id: "providers-table-heading",
        title: "Provider breakdown",
        caption: "Click any column header to sort providers. Totals stay pinned in the footer.",
        empty_text: "No provider usage recorded for this period.",
        columns: &PROVIDER_COLUMNS,
        rows: &rows,
        footer: &footer,
    })
}

pub(super) fn render_projects_table(
    projects: &[ProjectUsageSummary],
    usage: &UsageSummary,
) -> Html {
    let mut sorted: Vec<&ProjectUsageSummary> = projects.iter().collect();
    sorted.sort_by(|a, b| {
        b.total_tokens()
            .cmp(&a.total_tokens())
            .then_with(|| b.turns.cmp(&a.turns))
            .then_with(|| a.project_root.cmp(&b.project_root))
    });

    let roots: Vec<Option<&str>> = sorted
        .iter()
        .map(|project| project.project_root.as_deref())
        .collect();
    let labels = shorten_project_labels(&roots);

    let rows: Vec<Vec<SortableCell>> = sorted
        .into_iter()
        .zip(labels)
        .map(|(project, label)| {
            let total_tokens = project.total_tokens();
            vec![
                titled_string_cell(&label, project.project_root.as_deref()),
                u64_cell(project.sessions, format_int(project.sessions)),
                u64_cell(project.turns, format_int(project.turns)),
                u64_cell(project.error_turns, format_int(project.error_turns)),
                f64_cell(project.share_pct, format_pct(project.share_pct)),
                u64_cell(total_tokens, format_tokens(total_tokens)),
                opt_f64_cell(project.cache_hit_pct, format_pct),
                active_duration_cell(project.active_duration_ms),
                cost_coverage_cell(project.cost_coverage()),
            ]
        })
        .collect();

    let footer = [
        "Total".to_owned(),
        format_int(usage.sessions),
        format_int(usage.turns),
        format_int(usage.error_turns),
        "100.0%".to_owned(),
        format_tokens(usage.total_tokens()),
        format_opt(usage.cache_hit_pct, format_pct),
        format_active_duration_or_empty(usage.active_duration_ms),
        format_cost_coverage(usage.cost_coverage()),
    ];

    render_sortable_table(&SortableTable {
        heading_id: "projects-table-heading",
        title: "Project breakdown",
        caption: "Click any column header to sort projects. Hover a project name for its full path.",
        empty_text: "No project usage recorded for this period.",
        columns: &PROJECT_COLUMNS,
        rows: &rows,
        footer: &footer,
    })
}

pub(super) fn render_subagents_section(subagents: &SubagentSummary) -> Html {
    let total_turns = subagents
        .main
        .turns
        .saturating_add(subagents.subagent.turns);
    if total_turns == 0 {
        return html! {
            section class="report-section" aria-labelledby="subagents-heading" {
                h2 id="subagents-heading" class="section-heading" { "Subagents" }
                div class="empty-state" { "No turn attribution recorded for this period." }
            }
        };
    }

    let total_tokens = subagents
        .main
        .total_tokens()
        .saturating_add(subagents.subagent.total_tokens());
    let main_share = bucket_share(&subagents.main, total_tokens, total_turns);
    let sub_share = bucket_share(&subagents.subagent, total_tokens, total_turns);

    let mut sorted: Vec<&AgentProfileUsageSummary> = subagents.by_profile.iter().collect();
    sorted.sort_by(|a, b| {
        b.total_tokens()
            .cmp(&a.total_tokens())
            .then_with(|| b.turns.cmp(&a.turns))
            .then_with(|| a.agent_profile.cmp(&b.agent_profile))
    });

    let rows: Vec<Vec<SortableCell>> = sorted
        .into_iter()
        .map(|profile| {
            let name = profile.agent_profile.as_deref().unwrap_or("(default)");
            let total_tokens = profile.total_tokens();
            vec![
                string_cell(name),
                u64_cell(profile.turns, format_int(profile.turns)),
                u64_cell(profile.error_turns, format_int(profile.error_turns)),
                f64_cell(profile.share_pct, format_pct(profile.share_pct)),
                u64_cell(total_tokens, format_tokens(total_tokens)),
                opt_f64_cell(profile.cache_hit_pct, format_pct),
                active_duration_cell(profile.active_duration_ms),
                cost_coverage_cell(profile.cost_coverage()),
            ]
        })
        .collect();

    let sub = &subagents.subagent;
    let footer = [
        "Total".to_owned(),
        format_int(sub.turns),
        format_int(sub.error_turns),
        "100.0%".to_owned(),
        format_tokens(sub.total_tokens()),
        EMPTY_METRIC.to_owned(),
        format_active_duration_or_empty(sub.active_duration_ms),
        format_cost_coverage(sub.cost_coverage()),
    ];

    html! {
        section class="report-section" aria-labelledby="subagents-heading" {
            h2 id="subagents-heading" class="section-heading" { "Subagents" }
            div class="subagent-strip" {
                (render_subagent_bucket_card("Main agent", &subagents.main, main_share))
                (render_subagent_bucket_card("Subagents", &subagents.subagent, sub_share))
            }
            @if rows.is_empty() {
                div class="empty-state" { "No subagent profile turns recorded for this period." }
            } @else {
                p class="table-hint" {
                    "Click any column header to sort subagent profiles. Totals stay pinned in the footer."
                }
                div class="table-scroll"
                    tabindex="0"
                    role="region"
                    aria-label="Subagent profile breakdown" {
                    table class="data-table" data-sortable="" {
                        caption class="sr-only" {
                            "Subagent profile breakdown. Click any column header to sort."
                        }
                        (render_table_head(&SUBAGENT_PROFILE_COLUMNS))
                        (render_table_body(&SUBAGENT_PROFILE_COLUMNS, &rows))
                        (render_table_foot(&SUBAGENT_PROFILE_COLUMNS, &footer))
                    }
                }
            }
        }
    }
}

fn render_subagent_bucket_card(label: &str, bucket: &SubagentBucket, share_pct: f64) -> Html {
    let tokens = format_tokens(bucket.total_tokens());
    let turns = format_int(bucket.turns);
    let share = format_pct(share_pct);
    let active = format_active_duration_or_empty(bucket.active_duration_ms);
    let cost = format_cost_coverage(bucket.cost_coverage());

    html! {
        div class="kpi-card" {
            div class="kpi-label" { (label) }
            div class="kpi-value" { (tokens) " (" (share) ")" }
            div class="kpi-sub" {
                (turns) " turns | Active " (active) " | Cost " (cost)
            }
        }
    }
}

fn bucket_share(bucket: &SubagentBucket, total_tokens: u64, total_turns: u64) -> f64 {
    if total_tokens > 0 {
        ratio_pct(bucket.total_tokens(), total_tokens)
    } else {
        ratio_pct(bucket.turns, total_turns)
    }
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
                                title=[cell.title.as_deref()]
                                data-sort-value=[cell.sort_value.as_deref()] {
                                (cell.display)
                            }
                        } @else {
                            td class=[cls]
                                title=[cell.title.as_deref()]
                                data-sort-value=[cell.sort_value.as_deref()] {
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
    titled_string_cell(value, None)
}

fn titled_string_cell(value: &str, title: Option<&str>) -> SortableCell {
    SortableCell {
        display: value.to_owned(),
        sort_value: Some(value.to_owned()),
        title: title.map(str::to_owned),
        mono: true,
    }
}

fn u64_cell(value: u64, display: String) -> SortableCell {
    SortableCell {
        display,
        sort_value: Some(value.to_string()),
        title: None,
        mono: false,
    }
}

fn active_duration_cell(ms: u64) -> SortableCell {
    if ms == 0 {
        SortableCell {
            display: EMPTY_METRIC.to_owned(),
            sort_value: None,
            title: None,
            mono: false,
        }
    } else {
        u64_cell(ms, format_active_duration_ms(ms))
    }
}

fn format_active_duration_or_empty(ms: u64) -> String {
    if ms == 0 {
        EMPTY_METRIC.to_owned()
    } else {
        format_active_duration_ms(ms)
    }
}

fn f64_cell(value: f64, display: String) -> SortableCell {
    SortableCell {
        display,
        sort_value: value.is_finite().then(|| value.to_string()),
        title: None,
        mono: false,
    }
}

fn opt_f64_cell(value: Option<f64>, format: fn(f64) -> String) -> SortableCell {
    SortableCell {
        display: format_opt(value, format),
        sort_value: value.filter(|v| v.is_finite()).map(|v| v.to_string()),
        title: None,
        mono: false,
    }
}

fn opt_i64_cell(value: Option<i64>, format: fn(i64) -> String) -> SortableCell {
    SortableCell {
        display: format_opt(value, format),
        sort_value: value.map(|v| v.to_string()),
        title: None,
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
        title: None,
        mono: false,
    }
}
