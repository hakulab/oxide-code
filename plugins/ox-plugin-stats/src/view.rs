//! Declarative 4-tab `PluginView` builder for `/stats`.

use serde::{Deserialize, Serialize};

use crate::db::{StatsRange, StatsReport, ToolUsageSummary, UsageSummary, u64_to_f64};
use crate::report::{format_bytes, format_cost_usd, format_duration_ms, format_pct, format_tokens};

const TOP_MODELS_LIMIT: usize = 5;

/// Wire-compatible snapshot of the active session's context window passed via `command/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
pub struct SessionContextSnapshot {
    /// Active wire model identifier.
    pub model: String,
    /// Active provider name, if any.
    pub provider: Option<String>,
    /// Active session identifier, if any.
    pub session_id: Option<String>,
    /// Configured model context window size in tokens, if known.
    pub context_window: Option<u64>,
    /// Latest provider-reported context fill in tokens.
    #[serde(default)]
    pub latest_context_tokens: u64,
    /// Configured auto-compaction threshold percentage (`0..=100`), when enabled.
    pub auto_compact_threshold_pct: Option<u8>,
    /// Estimated tokens occupied by the active system prompt.
    #[serde(default)]
    pub system_tokens: u64,
    /// Estimated tokens occupied by active tool JSON schemas.
    #[serde(default)]
    pub tool_schema_tokens: u64,
    /// Estimated tokens occupied by a leading compaction summary message.
    #[serde(default)]
    pub compaction_summary_tokens: u64,
    /// Estimated tokens occupied by user text turns.
    #[serde(default)]
    pub user_tokens: u64,
    /// Estimated tokens occupied by assistant text and tool call arguments.
    #[serde(default)]
    pub assistant_tokens: u64,
    /// Estimated tokens occupied by tool result outputs.
    #[serde(default)]
    pub tool_output_tokens: u64,
    /// Estimated tokens occupied by reasoning and redacted reasoning blocks.
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Estimated tokens occupied by multimodal attachments.
    #[serde(default)]
    pub attachment_tokens: u64,
    /// Number of human user turns in the active conversation history.
    #[serde(default)]
    pub user_turns: u64,
    /// Number of assistant messages in the active conversation history.
    #[serde(default)]
    pub assistant_messages: u64,
    /// Number of registered tools exposed to the model.
    #[serde(default)]
    pub tool_count: u64,
    /// Number of deferred tool schemas currently loaded in the session.
    #[serde(default)]
    pub deferred_tools_loaded: u64,
    /// Number of tool result blocks in the active conversation history.
    #[serde(default)]
    pub tool_result_count: u64,
    /// Tool name and estimated token size of the largest tool result in the session, if any.
    pub largest_tool_output: Option<(String, u64)>,
}

/// Wire-compatible declarative `PluginView` serialized into `command/invoke` responses.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PluginView {
    /// Human-readable view title.
    pub title: String,
    /// Interactive timeframe filter presets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<ViewFilter>,
    /// Identifier of the currently active filter, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_filter: Option<String>,
    /// Ordered tabs rendered in the view.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<ViewTab>,
}

/// Filter preset in [`PluginView::filters`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewFilter {
    /// Stable filter identifier.
    pub id: String,
    /// Short display label.
    pub label: String,
    /// Command arguments passed when selected.
    pub args: String,
}

/// Single tab in [`PluginView::tabs`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ViewTab {
    /// Stable tab identifier.
    pub id: String,
    /// Short display label.
    pub label: String,
    /// Optional secondary scope label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    /// Whether top-level filters apply to this tab.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub filterable: bool,
    /// Ordered content blocks inside this tab.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<ViewBlock>,
}

/// Single KPI card in [`ViewBlock::KpiStrip`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KpiItem {
    /// Metric name.
    pub label: String,
    /// Formatted primary metric value.
    pub value: String,
    /// Optional secondary caption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Single calendar day entry in [`ViewBlock::Heatmap`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeatmapDay {
    /// ISO-8601 local date (`YYYY-MM-DD`).
    pub date: String,
    /// Raw metric value for this day.
    pub value: u64,
    /// Quantized visual intensity level (`0..=4`).
    pub level: u8,
}

/// Single horizontal bar entry in [`ViewBlock::BarList`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BarItem {
    /// Row label.
    pub label: String,
    /// Formatted value shown alongside the bar.
    pub value_label: String,
    /// Normalized fill ratio (`0.0..=1.0`).
    pub share: f64,
    /// Optional secondary caption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Horizontal text alignment for a [`TableColumn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnAlign {
    /// Left-aligned text.
    Left,
    /// Right-aligned numeric text.
    Right,
}

/// Column metadata for [`ViewBlock::Table`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableColumn {
    /// Column header label.
    pub header: String,
    /// Cell alignment.
    pub align: ColumnAlign,
    /// Drop priority (`0` is kept, while higher numbers drop first on narrow viewports).
    pub priority: u8,
}

/// Health status for [`ViewBlock::Meter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterStatus {
    /// Utilization is below 60%.
    Healthy,
    /// Utilization is between 60% and 80%.
    Caution,
    /// Utilization is above 80%.
    NearLimit,
}

/// Semantic color tone for a [`MeterSegment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterTone {
    /// Primary foreground accent.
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

/// Single proportional segment in [`ViewBlock::Meter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MeterSegment {
    /// Segment label.
    pub label: String,
    /// Segment magnitude in the meter's unit.
    pub value: u64,
    /// Optional secondary detail caption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Semantic color tone.
    pub tone: MeterTone,
}

/// Severity tone for [`ViewBlock::Notice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeTone {
    /// Informational callout.
    Info,
    /// Actionable tip.
    Tip,
    /// Warning callout.
    Warning,
}

/// Declarative content block inside a [`ViewTab`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewBlock {
    /// Horizontal strip of key performance indicators.
    KpiStrip {
        /// Ordered KPI cards.
        items: Vec<KpiItem>,
    },
    /// Calendar activity heatmap.
    Heatmap {
        /// Section heading.
        title: String,
        /// Optional subtitle.
        #[serde(skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        /// Daily activity entries.
        days: Vec<HeatmapDay>,
        /// Metric unit label.
        metric_label: String,
    },
    /// Ranked horizontal bar chart list.
    BarList {
        /// Section heading.
        title: String,
        /// Ordered bar entries.
        items: Vec<BarItem>,
    },
    /// Structured multi-column data table.
    Table {
        /// Optional heading.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Column metadata.
        columns: Vec<TableColumn>,
        /// Data rows aligned with `columns`.
        rows: Vec<Vec<String>>,
        /// Optional summary footer row.
        #[serde(skip_serializing_if = "Option::is_none")]
        footer: Option<Vec<String>>,
    },
    /// Segmented capacity utilization meter.
    Meter {
        /// Section heading.
        title: String,
        /// Optional subtitle.
        #[serde(skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        /// Total capacity in `unit`.
        total: u64,
        /// Currently used capacity in `unit`.
        used: u64,
        /// Unit label.
        unit: String,
        /// Optional threshold marker percentage (`0.0..=100.0`).
        #[serde(skip_serializing_if = "Option::is_none")]
        threshold_pct: Option<f64>,
        /// Overall health status.
        status: MeterStatus,
        /// Breakdown segments contributing to the meter.
        segments: Vec<MeterSegment>,
    },
    /// Inline callout banner.
    Notice {
        /// Visual tone.
        tone: NoticeTone,
        /// Notice body text.
        text: String,
    },
}

/// Builds the 4-tab declarative [`PluginView`] (`Overview`, `Models`, `Tools`, `Context`).
pub fn build_stats_view(
    range: StatsRange,
    report: &StatsReport,
    session_context: Option<&SessionContextSnapshot>,
) -> PluginView {
    PluginView {
        title: "Stats".to_owned(),
        filters: vec![
            ViewFilter {
                id: "7d".to_owned(),
                label: "7d".to_owned(),
                args: "7d".to_owned(),
            },
            ViewFilter {
                id: "30d".to_owned(),
                label: "30d".to_owned(),
                args: "30d".to_owned(),
            },
            ViewFilter {
                id: "all".to_owned(),
                label: "All".to_owned(),
                args: "all".to_owned(),
            },
        ],
        active_filter: range.filter_id().map(str::to_owned),
        tabs: vec![
            build_overview_tab(range, report),
            build_models_tab(range, &report.usage),
            build_tools_tab(range, &report.tools),
            build_context_tab(session_context),
        ],
    }
}

fn build_overview_tab(range: StatsRange, report: &StatsReport) -> ViewTab {
    let mut blocks = Vec::new();
    let usage = &report.usage;

    if usage.turns == 0 {
        blocks.push(ViewBlock::Notice {
            tone: NoticeTone::Info,
            text: format!(
                "No usage events recorded for {}. Start a conversation or switch the timeframe filter above.",
                range.label()
            ),
        });
        if report.heatmap.iter().any(|day| day.value > 0) {
            blocks.push(build_heatmap_block(report));
        }
    } else {
        blocks.push(build_kpi_strip(usage));
        if !report.heatmap.is_empty() {
            blocks.push(build_heatmap_block(report));
        }
        blocks.push(build_highlights_table(report));
        if !usage.by_model.is_empty() {
            blocks.push(build_top_models_bar_list(usage));
        }
    }

    ViewTab {
        id: "overview".to_owned(),
        label: "Overview".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        blocks,
    }
}

fn build_kpi_strip(usage: &UsageSummary) -> ViewBlock {
    let turns_detail = if usage.error_turns > 0 {
        format!("{} turns · {} err", usage.turns, usage.error_turns)
    } else {
        format!("{} turns", usage.turns)
    };

    let tokens_detail = format!(
        "{} in · {} out",
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens)
    );

    let cache_value = usage
        .cache_hit_pct
        .map_or_else(|| "--".to_owned(), format_pct);
    let cache_detail = format!("{} read", format_tokens(usage.cache_read_tokens));

    let latency_detail = match (usage.avg_duration_ms, usage.avg_ttft_ms) {
        (Some(dur), Some(ttft)) => Some(format!(
            "avg {} · TTFT {}",
            format_duration_ms(dur),
            format_duration_ms(ttft)
        )),
        (Some(dur), None) => Some(format!("avg {}", format_duration_ms(dur))),
        (None, Some(ttft)) => Some(format!("TTFT {}", format_duration_ms(ttft))),
        (None, None) => None,
    };

    let fourth_kpi = if let Some(cost_micros) = usage.cost_micros {
        let detail = match (usage.output_tps, latency_detail) {
            (Some(tps), Some(lat)) => Some(format!("{tps:.1} tok/s · {lat}")),
            (Some(tps), None) => Some(format!("{tps:.1} tok/s")),
            (None, lat) => lat,
        };
        KpiItem {
            label: "Est. Cost".to_owned(),
            value: format_cost_usd(cost_micros),
            detail,
        }
    } else {
        KpiItem {
            label: "Output TPS".to_owned(),
            value: usage
                .output_tps
                .map_or_else(|| "--".to_owned(), |tps| format!("{tps:.1} tok/s")),
            detail: latency_detail,
        }
    };

    ViewBlock::KpiStrip {
        items: vec![
            KpiItem {
                label: "Sessions".to_owned(),
                value: usage.sessions.to_string(),
                detail: Some(turns_detail),
            },
            KpiItem {
                label: "Total Tokens".to_owned(),
                value: format_tokens(usage.total_tokens()),
                detail: Some(tokens_detail),
            },
            KpiItem {
                label: "Cache Hit Rate".to_owned(),
                value: cache_value,
                detail: Some(cache_detail),
            },
            fourth_kpi,
        ],
    }
}

fn build_heatmap_block(report: &StatsReport) -> ViewBlock {
    let active_days = report.heatmap.iter().filter(|day| day.value > 0).count();
    let days = report
        .heatmap
        .iter()
        .map(|day| HeatmapDay {
            date: day.date.clone(),
            value: day.value,
            level: day.level,
        })
        .collect();

    ViewBlock::Heatmap {
        title: "Activity (last 24 weeks)".to_owned(),
        subtitle: Some(format!("{active_days} active days")),
        days,
        metric_label: "tokens".to_owned(),
    }
}

fn build_highlights_table(report: &StatsReport) -> ViewBlock {
    let mut rows = vec![
        vec![
            "Current streak".to_owned(),
            format_days(report.current_streak_days),
        ],
        vec![
            "Longest streak".to_owned(),
            format_days(report.longest_streak_days),
        ],
    ];

    if let Some((date, tokens)) = &report.peak_day {
        rows.push(vec![
            "Peak day".to_owned(),
            format!("{date} ({} tokens)", format_tokens(*tokens)),
        ]);
    }

    if let Some((model, share)) = &report.favorite_model {
        rows.push(vec![
            "Favorite model".to_owned(),
            format!("{model} ({})", format_pct(*share)),
        ]);
    }

    if let Some(avg_ms) = report.usage.avg_duration_ms {
        let value = match report.usage.avg_ttft_ms {
            Some(ttft) => format!(
                "{} (TTFT {})",
                format_duration_ms(avg_ms),
                format_duration_ms(ttft)
            ),
            None => format_duration_ms(avg_ms),
        };
        rows.push(vec!["Avg turn latency".to_owned(), value]);
    }

    ViewBlock::Table {
        title: Some("Highlights".to_owned()),
        columns: vec![
            TableColumn {
                header: "Metric".to_owned(),
                align: ColumnAlign::Left,
                priority: 0,
            },
            TableColumn {
                header: "Value".to_owned(),
                align: ColumnAlign::Right,
                priority: 0,
            },
        ],
        rows,
        footer: None,
    }
}

fn build_top_models_bar_list(usage: &UsageSummary) -> ViewBlock {
    let items = usage
        .by_model
        .iter()
        .take(TOP_MODELS_LIMIT)
        .map(|model| BarItem {
            label: model.model.clone(),
            value_label: format_tokens(model.total_tokens()),
            share: (model.share_pct / 100.0).clamp(0.0, 1.0),
            detail: Some(format!(
                "{} · {} turns",
                format_pct(model.share_pct),
                model.turns
            )),
        })
        .collect();

    ViewBlock::BarList {
        title: "Top Models".to_owned(),
        items,
    }
}

fn build_models_tab(range: StatsRange, usage: &UsageSummary) -> ViewTab {
    let blocks = if usage.by_model.is_empty() {
        vec![ViewBlock::Notice {
            tone: NoticeTone::Info,
            text: format!("No model usage recorded for {}.", range.label()),
        }]
    } else {
        let bar_items = usage
            .by_model
            .iter()
            .map(|model| BarItem {
                label: model.model.clone(),
                value_label: format_tokens(model.total_tokens()),
                share: (model.share_pct / 100.0).clamp(0.0, 1.0),
                detail: Some(format_pct(model.share_pct)),
            })
            .collect();

        vec![
            ViewBlock::BarList {
                title: "Token Share by Model".to_owned(),
                items: bar_items,
            },
            build_models_table(usage),
        ]
    };

    ViewTab {
        id: "models".to_owned(),
        label: "Models".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        blocks,
    }
}

fn build_models_table(usage: &UsageSummary) -> ViewBlock {
    let rows = usage
        .by_model
        .iter()
        .map(|model| {
            vec![
                model.model.clone(),
                model.turns.to_string(),
                format_tokens(model.input_tokens),
                format_tokens(model.output_tokens),
                model
                    .cache_hit_pct
                    .map_or_else(|| "--".to_owned(), format_pct),
                model
                    .output_tps
                    .map_or_else(|| "--".to_owned(), |tps| format!("{tps:.1}")),
                model
                    .cost_micros
                    .map_or_else(|| "--".to_owned(), format_cost_usd),
            ]
        })
        .collect();

    let footer = vec![
        "Total".to_owned(),
        usage.turns.to_string(),
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens),
        usage
            .cache_hit_pct
            .map_or_else(|| "--".to_owned(), format_pct),
        usage
            .output_tps
            .map_or_else(|| "--".to_owned(), |tps| format!("{tps:.1}")),
        usage
            .cost_micros
            .map_or_else(|| "--".to_owned(), format_cost_usd),
    ];

    ViewBlock::Table {
        title: Some("Model Breakdown".to_owned()),
        columns: vec![
            TableColumn {
                header: "Model".to_owned(),
                align: ColumnAlign::Left,
                priority: 0,
            },
            TableColumn {
                header: "Turns".to_owned(),
                align: ColumnAlign::Right,
                priority: 1,
            },
            TableColumn {
                header: "In".to_owned(),
                align: ColumnAlign::Right,
                priority: 0,
            },
            TableColumn {
                header: "Out".to_owned(),
                align: ColumnAlign::Right,
                priority: 0,
            },
            TableColumn {
                header: "Cache %".to_owned(),
                align: ColumnAlign::Right,
                priority: 2,
            },
            TableColumn {
                header: "TPS".to_owned(),
                align: ColumnAlign::Right,
                priority: 3,
            },
            TableColumn {
                header: "Est. Cost".to_owned(),
                align: ColumnAlign::Right,
                priority: 2,
            },
        ],
        rows,
        footer: Some(footer),
    }
}

fn build_tools_tab(range: StatsRange, tools: &[ToolUsageSummary]) -> ViewTab {
    let blocks = if tools.is_empty() {
        vec![ViewBlock::Notice {
            tone: NoticeTone::Info,
            text: format!("No tool calls recorded for {}.", range.label()),
        }]
    } else {
        let bar_items = tools
            .iter()
            .map(|tool| BarItem {
                label: tool.tool_name.clone(),
                value_label: format_calls(tool.calls),
                share: (tool.share_pct / 100.0).clamp(0.0, 1.0),
                detail: Some(format_pct(tool.share_pct)),
            })
            .collect();

        let rows = tools
            .iter()
            .map(|tool| {
                vec![
                    tool.tool_name.clone(),
                    tool.calls.to_string(),
                    format_pct(tool.share_pct),
                    format_pct(tool.error_pct),
                    tool.avg_duration_ms
                        .map_or_else(|| "--".to_owned(), format_duration_ms),
                    tool.avg_output_bytes
                        .map_or_else(|| "--".to_owned(), format_bytes),
                ]
            })
            .collect();

        let total_calls: u64 = tools.iter().map(|t| t.calls).sum();
        let total_errors: u64 = tools.iter().map(|t| t.error_count).sum();
        let overall_err_pct = if total_calls > 0 {
            (u64_to_f64(total_errors) / u64_to_f64(total_calls)) * 100.0
        } else {
            0.0
        };
        let overall_avg_ms = weighted_mean(tools, |t| (t.calls, t.avg_duration_ms));
        let overall_avg_bytes = weighted_mean(tools, |t| (t.calls, t.avg_output_bytes));

        let footer = vec![
            "Total".to_owned(),
            total_calls.to_string(),
            format_pct(100.0),
            format_pct(overall_err_pct),
            overall_avg_ms.map_or_else(|| "--".to_owned(), format_duration_ms),
            overall_avg_bytes.map_or_else(|| "--".to_owned(), format_bytes),
        ];

        vec![
            ViewBlock::BarList {
                title: "Tool Call Share".to_owned(),
                items: bar_items,
            },
            ViewBlock::Table {
                title: Some("Tool Breakdown".to_owned()),
                columns: vec![
                    TableColumn {
                        header: "Tool".to_owned(),
                        align: ColumnAlign::Left,
                        priority: 0,
                    },
                    TableColumn {
                        header: "Calls".to_owned(),
                        align: ColumnAlign::Right,
                        priority: 0,
                    },
                    TableColumn {
                        header: "Share".to_owned(),
                        align: ColumnAlign::Right,
                        priority: 1,
                    },
                    TableColumn {
                        header: "Err %".to_owned(),
                        align: ColumnAlign::Right,
                        priority: 1,
                    },
                    TableColumn {
                        header: "Avg Time".to_owned(),
                        align: ColumnAlign::Right,
                        priority: 2,
                    },
                    TableColumn {
                        header: "Avg Out".to_owned(),
                        align: ColumnAlign::Right,
                        priority: 3,
                    },
                ],
                rows,
                footer: Some(footer),
            },
        ]
    };

    ViewTab {
        id: "tools".to_owned(),
        label: "Tools".to_owned(),
        scope_label: Some(range.label().to_owned()),
        filterable: true,
        blocks,
    }
}

fn build_context_tab(session_context: Option<&SessionContextSnapshot>) -> ViewTab {
    let blocks = match session_context {
        None => vec![ViewBlock::Notice {
            tone: NoticeTone::Info,
            text: "No active session context snapshot is available. Run /stats inside an interactive session to inspect live context window usage.".to_owned(),
        }],
        Some(ctx) => build_context_blocks(ctx),
    };

    ViewTab {
        id: "context".to_owned(),
        label: "Context".to_owned(),
        scope_label: Some("Current session".to_owned()),
        filterable: false,
        blocks,
    }
}

struct ContextMetrics {
    used: u64,
    total: u64,
    free: u64,
    fill_pct: Option<f64>,
    status: MeterStatus,
    conversation_tokens: u64,
    tool_defs_detail: String,
    conversation_detail: String,
    tool_out_detail: String,
}

impl ContextMetrics {
    fn from_snapshot(ctx: &SessionContextSnapshot) -> Self {
        let used = ctx.latest_context_tokens;
        let total = ctx.context_window.unwrap_or(used);
        let free = total.saturating_sub(used);
        let fill_pct = ctx
            .context_window
            .filter(|&w| w > 0)
            .map(|w| (u64_to_f64(used) / u64_to_f64(w)) * 100.0);
        let status = match fill_pct {
            Some(pct) if pct > 80.0 => MeterStatus::NearLimit,
            Some(pct) if pct >= 60.0 => MeterStatus::Caution,
            _ => MeterStatus::Healthy,
        };
        let conversation_tokens = ctx
            .user_tokens
            .saturating_add(ctx.assistant_tokens)
            .saturating_add(ctx.compaction_summary_tokens)
            .saturating_add(ctx.attachment_tokens);
        let tool_defs_detail = if ctx.deferred_tools_loaded > 0 {
            format!(
                "{} tools ({} deferred loaded)",
                ctx.tool_count, ctx.deferred_tools_loaded
            )
        } else {
            format!("{} tools", ctx.tool_count)
        };
        let conversation_detail = format!(
            "{} user · {} assistant",
            ctx.user_turns, ctx.assistant_messages
        );
        let tool_out_detail = match &ctx.largest_tool_output {
            Some((name, tokens)) => format!(
                "{} results · largest: {name} ({})",
                ctx.tool_result_count,
                format_tokens(*tokens)
            ),
            None => format!("{} results", ctx.tool_result_count),
        };

        Self {
            used,
            total,
            free,
            fill_pct,
            status,
            conversation_tokens,
            tool_defs_detail,
            conversation_detail,
            tool_out_detail,
        }
    }
}

fn build_context_blocks(ctx: &SessionContextSnapshot) -> Vec<ViewBlock> {
    let metrics = ContextMetrics::from_snapshot(ctx);
    vec![
        build_context_meter(ctx, &metrics),
        build_context_table(ctx, &metrics),
        build_context_notice(metrics.status),
    ]
}

fn build_context_meter(ctx: &SessionContextSnapshot, m: &ContextMetrics) -> ViewBlock {
    let mut segments = vec![
        MeterSegment {
            label: "System prompt".to_owned(),
            value: ctx.system_tokens,
            detail: None,
            tone: MeterTone::Primary,
        },
        MeterSegment {
            label: "Tool definitions".to_owned(),
            value: ctx.tool_schema_tokens,
            detail: Some(m.tool_defs_detail.clone()),
            tone: MeterTone::Accent,
        },
        MeterSegment {
            label: "Conversation messages".to_owned(),
            value: m.conversation_tokens,
            detail: Some(m.conversation_detail.clone()),
            tone: MeterTone::Success,
        },
        MeterSegment {
            label: "Tool outputs".to_owned(),
            value: ctx.tool_output_tokens,
            detail: Some(m.tool_out_detail.clone()),
            tone: MeterTone::Warning,
        },
        MeterSegment {
            label: "Reasoning / thinking".to_owned(),
            value: ctx.reasoning_tokens,
            detail: None,
            tone: MeterTone::Error,
        },
    ];
    if ctx.context_window.is_some() {
        segments.push(MeterSegment {
            label: "Free space".to_owned(),
            value: m.free,
            detail: None,
            tone: MeterTone::Muted,
        });
    }

    let model_label = match &ctx.provider {
        Some(provider) => format!("{} ({provider})", ctx.model),
        None => ctx.model.clone(),
    };
    let subtitle = match m.fill_pct {
        Some(pct) => format!(
            "{model_label} · {} of {}",
            format_pct(pct),
            format_tokens(m.total)
        ),
        None => format!(
            "{model_label} · {} used (window unknown)",
            format_tokens(m.used)
        ),
    };

    ViewBlock::Meter {
        title: "Context Window".to_owned(),
        subtitle: Some(subtitle),
        total: m.total,
        used: m.used,
        unit: "tokens".to_owned(),
        threshold_pct: ctx.auto_compact_threshold_pct.map(f64::from),
        status: m.status,
        segments,
    }
}

fn build_context_table(ctx: &SessionContextSnapshot, m: &ContextMetrics) -> ViewBlock {
    let share_denom = if m.total > 0 { m.total } else { m.used };
    let share_cell = |tokens: u64| {
        if share_denom > 0 {
            format_pct((u64_to_f64(tokens) / u64_to_f64(share_denom)) * 100.0)
        } else {
            "0.0%".to_owned()
        }
    };

    let mut rows = vec![
        vec![
            "System prompt".to_owned(),
            format_tokens(ctx.system_tokens),
            share_cell(ctx.system_tokens),
            "Active system prompt".to_owned(),
        ],
        vec![
            "Tool definitions".to_owned(),
            format_tokens(ctx.tool_schema_tokens),
            share_cell(ctx.tool_schema_tokens),
            m.tool_defs_detail.clone(),
        ],
        vec![
            "Conversation messages".to_owned(),
            format_tokens(m.conversation_tokens),
            share_cell(m.conversation_tokens),
            m.conversation_detail.clone(),
        ],
        vec![
            "Tool outputs".to_owned(),
            format_tokens(ctx.tool_output_tokens),
            share_cell(ctx.tool_output_tokens),
            m.tool_out_detail.clone(),
        ],
        vec![
            "Reasoning / thinking".to_owned(),
            format_tokens(ctx.reasoning_tokens),
            share_cell(ctx.reasoning_tokens),
            "Reasoning blocks".to_owned(),
        ],
    ];
    if ctx.context_window.is_some() {
        rows.push(vec![
            "Free space".to_owned(),
            format_tokens(m.free),
            share_cell(m.free),
            "Remaining context window".to_owned(),
        ]);
    }

    ViewBlock::Table {
        title: Some("Context Breakdown".to_owned()),
        columns: vec![
            TableColumn {
                header: "Category".to_owned(),
                align: ColumnAlign::Left,
                priority: 0,
            },
            TableColumn {
                header: "Tokens".to_owned(),
                align: ColumnAlign::Right,
                priority: 0,
            },
            TableColumn {
                header: "Share".to_owned(),
                align: ColumnAlign::Right,
                priority: 1,
            },
            TableColumn {
                header: "Details".to_owned(),
                align: ColumnAlign::Left,
                priority: 2,
            },
        ],
        rows,
        footer: Some(vec![
            "Total Used".to_owned(),
            format_tokens(m.used),
            m.fill_pct.map_or_else(|| "--".to_owned(), format_pct),
            ctx.context_window.map_or_else(
                || "Window size unknown".to_owned(),
                |w| format!("of {} window", format_tokens(w)),
            ),
        ]),
    }
}

fn build_context_notice(status: MeterStatus) -> ViewBlock {
    let (tone, text) = match status {
        MeterStatus::NearLimit => (
            NoticeTone::Warning,
            "Context window is near capacity. Run /compact [focus] to summarize earlier turns, or /clear to start a fresh session.",
        ),
        MeterStatus::Caution => (
            NoticeTone::Tip,
            "Context usage is elevated. Run /compact [focus] to reclaim space before starting a new subtask, or /clear to reset.",
        ),
        MeterStatus::Healthy => (
            NoticeTone::Tip,
            "Context usage is healthy. Use /compact [focus] anytime to trim older history or /clear to start fresh.",
        ),
    };
    ViewBlock::Notice {
        tone,
        text: text.to_owned(),
    }
}

fn weighted_mean<T>(items: &[T], extract: impl Fn(&T) -> (u64, Option<f64>)) -> Option<f64> {
    let mut weight_sum: u64 = 0;
    let mut weighted_total: f64 = 0.0;
    for item in items {
        let (weight, value) = extract(item);
        if let Some(v) = value
            && weight > 0
        {
            weight_sum = weight_sum.saturating_add(weight);
            weighted_total += v * u64_to_f64(weight);
        }
    }
    if weight_sum == 0 {
        None
    } else {
        Some(weighted_total / u64_to_f64(weight_sum))
    }
}

fn format_days(days: u64) -> String {
    if days == 1 {
        "1 day".to_owned()
    } else {
        format!("{days} days")
    }
}

fn format_calls(calls: u64) -> String {
    if calls == 1 {
        "1 call".to_owned()
    } else {
        format!("{calls} calls")
    }
}

#[cfg(test)]
mod tests {
    use ox_core::plugin::{
        MeterStatus as CoreMeterStatus, NoticeTone as CoreNoticeTone, PluginView as CorePluginView,
        SessionContextSnapshot as CoreSessionContextSnapshot, ViewBlock as CoreViewBlock,
    };

    use super::{SessionContextSnapshot, build_stats_view};
    use crate::db::{
        DailyActivity, ModelUsageSummary, StatsRange, StatsReport, ToolUsageSummary, UsageSummary,
    };

    fn sample_report() -> StatsReport {
        StatsReport {
            usage: UsageSummary {
                sessions: 4,
                turns: 12,
                error_turns: 1,
                input_tokens: 40_000,
                output_tokens: 10_000,
                cache_read_tokens: 60_000,
                cache_write_tokens: 5_000,
                reasoning_tokens: 2_000,
                cost_micros: Some(125_000),
                avg_duration_ms: Some(1_500.0),
                avg_ttft_ms: Some(250.0),
                output_tps: Some(55.5),
                cache_hit_pct: Some(57.1),
                by_model: vec![
                    ModelUsageSummary {
                        model: "test-model".to_owned(),
                        provider: "test-provider".to_owned(),
                        turns: 8,
                        share_pct: 75.0,
                        input_tokens: 30_000,
                        output_tokens: 7_500,
                        cache_read_tokens: 45_000,
                        cache_write_tokens: 3_750,
                        reasoning_tokens: 1_500,
                        cache_hit_pct: Some(57.1),
                        avg_duration_ms: Some(1_400.0),
                        output_tps: Some(60.0),
                        cost_micros: Some(100_000),
                    },
                    ModelUsageSummary {
                        model: "test-model-alt".to_owned(),
                        provider: "test-provider".to_owned(),
                        turns: 4,
                        share_pct: 25.0,
                        input_tokens: 10_000,
                        output_tokens: 2_500,
                        cache_read_tokens: 15_000,
                        cache_write_tokens: 1_250,
                        reasoning_tokens: 500,
                        cache_hit_pct: Some(57.1),
                        avg_duration_ms: Some(1_700.0),
                        output_tps: Some(45.0),
                        cost_micros: Some(25_000),
                    },
                ],
            },
            heatmap: vec![
                DailyActivity {
                    date: "2026-06-09".to_owned(),
                    value: 50_000,
                    level: 2,
                },
                DailyActivity {
                    date: "2026-06-10".to_owned(),
                    value: 65_000,
                    level: 4,
                },
            ],
            current_streak_days: 2,
            longest_streak_days: 5,
            peak_day: Some(("2026-06-10".to_owned(), 65_000)),
            favorite_model: Some(("test-model".to_owned(), 75.0)),
            tools: vec![
                ToolUsageSummary {
                    tool_name: "read".to_owned(),
                    calls: 15,
                    share_pct: 75.0,
                    error_count: 0,
                    error_pct: 0.0,
                    avg_duration_ms: Some(18.0),
                    avg_output_bytes: Some(2_048.0),
                },
                ToolUsageSummary {
                    tool_name: "bash".to_owned(),
                    calls: 5,
                    share_pct: 25.0,
                    error_count: 1,
                    error_pct: 20.0,
                    avg_duration_ms: Some(320.0),
                    avg_output_bytes: Some(512.0),
                },
            ],
        }
    }

    fn sample_session_context(used: u64, window: u64) -> SessionContextSnapshot {
        let core_ctx = CoreSessionContextSnapshot {
            model: "test-model".to_owned(),
            provider: Some("test-provider".to_owned()),
            session_id: Some("s1".to_owned()),
            context_window: Some(window),
            latest_context_tokens: used,
            auto_compact_threshold_pct: Some(85),
            system_tokens: 1_200,
            tool_schema_tokens: 2_400,
            compaction_summary_tokens: 0,
            user_tokens: 4_000,
            assistant_tokens: 6_000,
            tool_output_tokens: 8_000,
            reasoning_tokens: 1_000,
            attachment_tokens: 0,
            user_turns: 4,
            assistant_messages: 5,
            tool_count: 10,
            deferred_tools_loaded: 2,
            tool_result_count: 6,
            largest_tool_output: Some(("bash".to_owned(), 3_500)),
        };
        let encoded = serde_json::to_value(&core_ctx).expect("core snapshot should serialize");
        serde_json::from_value(encoded).expect("plugin snapshot should deserialize from core wire")
    }

    #[test]
    fn build_stats_view_deserializes_into_core_plugin_view_with_all_four_tabs() {
        let report = sample_report();
        let ctx = sample_session_context(170_000, 200_000);
        let view = build_stats_view(StatsRange::Month, &report, Some(&ctx));

        let raw = serde_json::to_value(&view).expect("view should serialize");
        let parsed: CorePluginView =
            serde_json::from_value(raw).expect("view should match ox-core PluginView schema");

        assert_eq!(parsed.title, "Stats");
        assert_eq!(parsed.filters.len(), 3);
        assert_eq!(parsed.active_filter.as_deref(), Some("30d"));
        assert_eq!(parsed.tabs.len(), 4);

        let tab_ids: Vec<&str> = parsed.tabs.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(tab_ids, vec!["overview", "models", "tools", "context"]);
        assert!(parsed.tabs[0].filterable);
        assert!(parsed.tabs[1].filterable);
        assert!(parsed.tabs[2].filterable);
        assert!(!parsed.tabs[3].filterable);
        assert_eq!(
            parsed.tabs[3].scope_label.as_deref(),
            Some("Current session")
        );

        assert!(matches!(
            parsed.tabs[0].blocks[0],
            CoreViewBlock::KpiStrip { .. }
        ));
        assert!(matches!(
            parsed.tabs[0].blocks[1],
            CoreViewBlock::Heatmap { .. }
        ));

        let CoreViewBlock::Meter {
            status,
            threshold_pct,
            segments,
            ..
        } = &parsed.tabs[3].blocks[0]
        else {
            panic!("context tab first block should be a Meter");
        };
        assert_eq!(*status, CoreMeterStatus::NearLimit);
        assert_eq!(*threshold_pct, Some(85.0));
        assert_eq!(segments.len(), 6);

        let CoreViewBlock::Notice { tone, text } = &parsed.tabs[3].blocks[2] else {
            panic!("context tab third block should be a Notice");
        };
        assert_eq!(*tone, CoreNoticeTone::Warning);
        assert!(text.contains("/compact [focus]"));
    }

    #[test]
    fn overview_swaps_fourth_kpi_to_output_tps_when_unpriced() {
        let mut report = sample_report();
        report.usage.cost_micros = None;

        let view = build_stats_view(StatsRange::Month, &report, None);
        let parsed: CorePluginView =
            serde_json::from_value(serde_json::to_value(&view).expect("serialize"))
                .expect("deserialize");

        let CoreViewBlock::KpiStrip { items } = &parsed.tabs[0].blocks[0] else {
            panic!("overview first block should be KpiStrip");
        };
        assert_eq!(items[3].label, "Output TPS");
        assert_eq!(items[3].value, "55.5 tok/s");
        assert_eq!(items[3].detail.as_deref(), Some("avg 1.50s · TTFT 250ms"));
    }

    #[test]
    fn overview_keeps_populated_heatmap_when_timeframe_is_empty() {
        let report = StatsReport {
            heatmap: vec![
                DailyActivity {
                    date: "2026-06-09".to_owned(),
                    value: 0,
                    level: 0,
                },
                DailyActivity {
                    date: "2026-06-10".to_owned(),
                    value: 25_000,
                    level: 4,
                },
            ],
            ..StatsReport::default()
        };

        let view = build_stats_view(StatsRange::Day, &report, None);
        let parsed: CorePluginView =
            serde_json::from_value(serde_json::to_value(&view).expect("serialize"))
                .expect("deserialize");

        assert_eq!(parsed.tabs[0].blocks.len(), 2);
        assert!(matches!(
            parsed.tabs[0].blocks[0],
            CoreViewBlock::Notice { .. }
        ));
        assert!(matches!(
            parsed.tabs[0].blocks[1],
            CoreViewBlock::Heatmap {
                subtitle: Some(ref s),
                ..
            } if s == "1 active days"
        ));
    }

    #[test]
    fn build_stats_view_handles_empty_report_and_missing_context() {
        let view = build_stats_view(StatsRange::Week, &StatsReport::default(), None);
        let raw = serde_json::to_value(&view).expect("view should serialize");
        let parsed: CorePluginView =
            serde_json::from_value(raw).expect("empty view should deserialize");

        assert_eq!(parsed.active_filter.as_deref(), Some("7d"));
        for tab in &parsed.tabs {
            assert!(
                matches!(tab.blocks.first(), Some(CoreViewBlock::Notice { .. })),
                "tab {} should show empty-state Notice",
                tab.id
            );
        }
    }

    #[test]
    fn context_meter_status_transitions_across_thresholds() {
        let cases = [
            ("59_pct", 59_000, CoreMeterStatus::Healthy),
            ("60_pct", 60_000, CoreMeterStatus::Caution),
            ("80_pct", 80_000, CoreMeterStatus::Caution),
            ("81_pct", 81_000, CoreMeterStatus::NearLimit),
        ];

        for (name, used, expected_status) in cases {
            let view = build_stats_view(
                StatsRange::All,
                &StatsReport::default(),
                Some(&sample_session_context(used, 100_000)),
            );
            let parsed: CorePluginView =
                serde_json::from_value(serde_json::to_value(&view).expect("serialize"))
                    .expect("deserialize");
            let CoreViewBlock::Meter { status, .. } = &parsed.tabs[3].blocks[0] else {
                panic!("case `{name}` context tab first block should be a Meter");
            };
            assert_eq!(*status, expected_status, "case `{name}`");
        }
    }

    #[test]
    fn context_window_unknown_stays_healthy_without_false_near_limit_warning() {
        let mut ctx = sample_session_context(42_000, 200_000);
        ctx.context_window = None;
        ctx.provider = None;

        let view = build_stats_view(StatsRange::Month, &StatsReport::default(), Some(&ctx));
        let parsed: CorePluginView =
            serde_json::from_value(serde_json::to_value(&view).expect("serialize"))
                .expect("deserialize");

        let CoreViewBlock::Meter {
            status,
            subtitle,
            segments,
            ..
        } = &parsed.tabs[3].blocks[0]
        else {
            panic!("context tab first block should be a Meter");
        };
        assert_eq!(*status, CoreMeterStatus::Healthy);
        assert_eq!(
            subtitle.as_deref(),
            Some("test-model · 42.0K used (window unknown)")
        );
        assert_eq!(segments.len(), 5);

        let CoreViewBlock::Table { footer, .. } = &parsed.tabs[3].blocks[1] else {
            panic!("context tab second block should be a Table");
        };
        let footer = footer.as_ref().expect("context table should have footer");
        assert_eq!(footer[2], "--");
        assert_eq!(footer[3], "Window size unknown");

        let CoreViewBlock::Notice { tone, .. } = &parsed.tabs[3].blocks[2] else {
            panic!("context tab third block should be a Notice");
        };
        assert_eq!(*tone, CoreNoticeTone::Tip);
    }
}
