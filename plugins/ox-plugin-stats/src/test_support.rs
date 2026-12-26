use std::path::Path;

use crate::db::{
    ActivityRhythm, AgentProfileUsageSummary, DailyActivity, DailyTrendPoint, HourlyActivity,
    ModelUsageSummary, ProjectUsageSummary, ProviderUsageSummary, StatsReport, SubagentBucket,
    SubagentSummary, ToolUsageSummary, UsageSummary, WeekdayActivity,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AttributionRow {
    pub(crate) session_id: Option<String>,
    pub(crate) project_root: Option<String>,
    pub(crate) is_subagent: i64,
    pub(crate) agent_profile: Option<String>,
}

pub(crate) fn read_attribution_rows(db_path: &Path) -> Vec<AttributionRow> {
    let conn = rusqlite::Connection::open(db_path).expect("open sqlite for attribution rows");
    conn.prepare(
        "SELECT session_id, project_root, is_subagent, agent_profile FROM usage_events ORDER BY id ASC",
    )
    .expect("prepare select")
    .query_map([], |row| {
        Ok(AttributionRow {
            session_id: row.get(0)?,
            project_root: row.get(1)?,
            is_subagent: row.get(2)?,
            agent_profile: row.get(3)?,
        })
    })
    .expect("query rows")
    .collect::<Result<_, _>>()
    .expect("collect rows")
}

pub(crate) fn sample_stats_report() -> StatsReport {
    StatsReport {
        usage: sample_usage(),
        by_provider: vec![ProviderUsageSummary {
            provider: "test-provider".to_owned(),
            turns: 12,
            error_turns: 2,
            share_pct: 100.0,
            input_tokens: 120_000,
            output_tokens: 30_000,
            cache_read_tokens: 80_000,
            cache_write_tokens: 10_000,
            cache_hit_pct: Some(38.1),
            output_tps: Some(45.2),
            avg_duration_ms: Some(1_850.0),
            cost_micros: Some(1_250_000),
            priced_turns: 12,
        }],
        by_project: sample_projects(),
        subagents: sample_subagents(),
        activity_rhythm: sample_rhythm(),
        heatmap: vec![DailyActivity {
            date: "2026-12-01".to_owned(),
            value: 15_000,
            level: 3,
        }],
        daily_trends: sample_trends(),
        current_streak_days: 2,
        longest_streak_days: 5,
        peak_day: Some(("2026-12-01".to_owned(), 145_000)),
        favorite_model: Some(("test-model".to_owned(), 100.0)),
        tools: vec![ToolUsageSummary {
            tool_name: "bash".to_owned(),
            calls: 6,
            share_pct: 100.0,
            error_count: 1,
            error_pct: 16.7,
            avg_duration_ms: Some(2_400.0),
            max_duration_ms: Some(12_000),
            duration_samples: 6,
            avg_output_bytes: Some(2_048.0),
            output_bytes_samples: 6,
        }],
    }
}

fn sample_usage() -> UsageSummary {
    UsageSummary {
        sessions: 4,
        turns: 12,
        error_turns: 2,
        input_tokens: 120_000,
        output_tokens: 30_000,
        cache_read_tokens: 80_000,
        cache_write_tokens: 10_000,
        cache_hit_pct: Some(38.1),
        avg_duration_ms: Some(1_850.0),
        avg_ttft_ms: Some(320.0),
        output_tps: Some(45.2),
        cost_micros: Some(1_250_000),
        priced_turns: 12,
        active_duration_ms: 22_200,
        by_model: vec![ModelUsageSummary {
            model: "test-model".to_owned(),
            turns: 12,
            error_turns: 2,
            share_pct: 100.0,
            input_tokens: 120_000,
            output_tokens: 30_000,
            cache_read_tokens: 80_000,
            cache_write_tokens: 10_000,
            cache_hit_pct: Some(38.1),
            output_tps: Some(45.2),
            avg_duration_ms: Some(1_850.0),
            avg_ttft_ms: Some(320.0),
            cost_micros: Some(1_250_000),
            priced_turns: 12,
        }],
    }
}

fn sample_trends() -> Vec<DailyTrendPoint> {
    vec![
        DailyTrendPoint {
            date: "2026-11-30".to_owned(),
            turns: 5,
            error_turns: 1,
            sessions: 2,
            input_tokens: 50_000,
            output_tokens: 10_000,
            cache_read_tokens: 30_000,
            cache_write_tokens: 5_000,
            reasoning_tokens: 1_000,
            cost_micros: Some(500_000),
            cache_hit_pct: Some(35.3),
            avg_duration_ms: Some(1_500.0),
        },
        DailyTrendPoint {
            date: "2026-12-01".to_owned(),
            turns: 7,
            error_turns: 1,
            sessions: 2,
            input_tokens: 70_000,
            output_tokens: 20_000,
            cache_read_tokens: 50_000,
            cache_write_tokens: 5_000,
            reasoning_tokens: 2_000,
            cost_micros: Some(750_000),
            cache_hit_pct: Some(40.0),
            avg_duration_ms: Some(2_100.0),
        },
    ]
}

fn sample_projects() -> Vec<ProjectUsageSummary> {
    vec![
        ProjectUsageSummary {
            project_root: Some("/workspace/work/api".to_owned()),
            sessions: 2,
            turns: 7,
            error_turns: 1,
            share_pct: 58.3,
            input_tokens: 70_000,
            output_tokens: 18_000,
            cache_read_tokens: 46_000,
            cache_write_tokens: 6_000,
            cache_hit_pct: Some(37.7),
            active_duration_ms: 13_000,
            cost_micros: Some(750_000),
            priced_turns: 7,
        },
        ProjectUsageSummary {
            project_root: Some("/workspace/personal/api".to_owned()),
            sessions: 1,
            turns: 3,
            error_turns: 1,
            share_pct: 25.0,
            input_tokens: 30_000,
            output_tokens: 7_000,
            cache_read_tokens: 20_000,
            cache_write_tokens: 3_000,
            cache_hit_pct: Some(37.7),
            active_duration_ms: 6_000,
            cost_micros: Some(300_000),
            priced_turns: 3,
        },
        ProjectUsageSummary {
            project_root: None,
            sessions: 1,
            turns: 2,
            error_turns: 0,
            share_pct: 16.7,
            input_tokens: 20_000,
            output_tokens: 5_000,
            cache_read_tokens: 14_000,
            cache_write_tokens: 1_000,
            cache_hit_pct: Some(40.0),
            active_duration_ms: 3_200,
            cost_micros: Some(200_000),
            priced_turns: 2,
        },
    ]
}

fn sample_subagents() -> SubagentSummary {
    SubagentSummary {
        main: SubagentBucket {
            turns: 9,
            error_turns: 2,
            input_tokens: 90_000,
            output_tokens: 22_000,
            cache_read_tokens: 60_000,
            cache_write_tokens: 8_000,
            active_duration_ms: 16_200,
            cost_micros: Some(950_000),
            priced_turns: 9,
        },
        subagent: SubagentBucket {
            turns: 3,
            error_turns: 0,
            input_tokens: 30_000,
            output_tokens: 8_000,
            cache_read_tokens: 20_000,
            cache_write_tokens: 2_000,
            active_duration_ms: 6_000,
            cost_micros: Some(300_000),
            priced_turns: 3,
        },
        by_profile: vec![AgentProfileUsageSummary {
            agent_profile: Some("reviewer".to_owned()),
            turns: 3,
            error_turns: 0,
            share_pct: 100.0,
            input_tokens: 30_000,
            output_tokens: 8_000,
            cache_read_tokens: 20_000,
            cache_write_tokens: 2_000,
            cache_hit_pct: Some(38.5),
            active_duration_ms: 6_000,
            cost_micros: Some(300_000),
            priced_turns: 3,
        }],
    }
}

fn sample_rhythm() -> ActivityRhythm {
    ActivityRhythm {
        by_hour: (0..24)
            .map(|hour| match hour {
                10 => HourlyActivity {
                    hour,
                    turns: 4,
                    tokens: 95_000,
                },
                14 => HourlyActivity {
                    hour,
                    turns: 6,
                    tokens: 145_000,
                },
                _ => HourlyActivity {
                    hour,
                    turns: 0,
                    tokens: 0,
                },
            })
            .collect(),
        by_weekday: (0..7)
            .map(|weekday| match weekday {
                0 => WeekdayActivity {
                    weekday,
                    turns: 5,
                    tokens: 95_000,
                },
                1 => WeekdayActivity {
                    weekday,
                    turns: 7,
                    tokens: 145_000,
                },
                _ => WeekdayActivity {
                    weekday,
                    turns: 0,
                    tokens: 0,
                },
            })
            .collect(),
        peak_hour: Some(14),
        peak_weekday: Some(1),
    }
}
