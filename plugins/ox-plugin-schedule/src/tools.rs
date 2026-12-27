//! Deferred model tools (`schedule_create`, `schedule_list`, `schedule_cancel`).

use anyhow::{Context as _, Result, anyhow, bail};
use jiff::Timestamp;
use ox_protocol::plugin::{ToolCallParams, ToolCallResult, ToolDefinition};
use serde::Deserialize;
use serde_json::json;

use crate::cron::{CronExpr, resolve_timezone};
use crate::engine::ScheduleEngine;
use crate::store::Trigger;

pub(crate) fn schedule_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "schedule_create".to_owned(),
            description: "Schedule a one-shot timer, recurring interval, or cron prompt wake-up for this session.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Prompt text delivered to the session when the schedule fires."
                    },
                    "in_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Fire once after this many seconds."
                    },
                    "fire_at": {
                        "type": "string",
                        "description": "ISO-8601 / RFC 3339 timestamp for a one-shot wake-up (for example 2026-12-27T15:00:00Z)."
                    },
                    "every_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Repeat every N seconds."
                    },
                    "cron": {
                        "type": "string",
                        "description": "Standard 5-field cron expression (minute hour dom month dow)."
                    },
                    "tz": {
                        "type": "string",
                        "description": "Optional IANA timezone name for cron schedules (defaults to local system timezone)."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
            deferred: true,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("prompt".to_owned()),
        },
        ToolDefinition {
            name: "schedule_list".to_owned(),
            description: "List scheduled timers and cron jobs.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "include_disabled": {
                        "type": "boolean",
                        "description": "Include paused or completed schedules (defaults to true)."
                    }
                },
                "additionalProperties": false
            }),
            deferred: true,
            read_only: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        },
        ToolDefinition {
            name: "schedule_cancel".to_owned(),
            description: "Cancel and remove a scheduled timer or cron job by ID.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Schedule identifier returned by schedule_create or schedule_list."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }),
            deferred: true,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("id".to_owned()),
        },
    ]
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    prompt: String,
    in_secs: Option<u64>,
    fire_at: Option<String>,
    every_secs: Option<u64>,
    cron: Option<String>,
    tz: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    include_disabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelArgs {
    id: String,
}

pub(crate) fn handle_tool_call(engine: &ScheduleEngine, params: &ToolCallParams) -> ToolCallResult {
    let outcome = match params.name.as_str() {
        "schedule_create" => handle_create(engine, params),
        "schedule_list" => handle_list(engine, params),
        "schedule_cancel" => handle_cancel(engine, params),
        other => Err(anyhow!("unknown tool `{other}`")),
    };

    match outcome {
        Ok(content) => ToolCallResult {
            content,
            is_error: false,
            display: None,
            file_changes: Vec::new(),
        },
        Err(err) => ToolCallResult {
            content: format!("{err:#}"),
            is_error: true,
            display: None,
            file_changes: Vec::new(),
        },
    }
}

fn handle_create(engine: &ScheduleEngine, params: &ToolCallParams) -> Result<String> {
    let args: CreateArgs = serde_json::from_value(params.arguments.clone())
        .context("invalid arguments for `schedule_create`")?;

    let spec_count = usize::from(args.in_secs.is_some())
        + usize::from(args.fire_at.is_some())
        + usize::from(args.every_secs.is_some())
        + usize::from(args.cron.is_some());

    if spec_count != 1 {
        bail!("exactly one of `in_secs`, `fire_at`, `every_secs`, or `cron` must be provided");
    }

    let trigger = if let Some(secs) = args.in_secs {
        if secs == 0 {
            bail!("`in_secs` must be >= 1");
        }
        let delta_ms = i64::try_from(secs)
            .ok()
            .and_then(|s| s.checked_mul(1_000))
            .context("`in_secs` overflow")?;
        let fire_at_ms = engine
            .now_ms()
            .checked_add(delta_ms)
            .context("fire timestamp overflow")?;
        Trigger::OneShot { fire_at_ms }
    } else if let Some(raw_ts) = args.fire_at {
        let ts: Timestamp = raw_ts
            .trim()
            .parse()
            .with_context(|| format!("invalid ISO-8601 `fire_at` timestamp `{raw_ts}`"))?;
        Trigger::OneShot {
            fire_at_ms: ts.as_millisecond(),
        }
    } else if let Some(every_secs) = args.every_secs {
        Trigger::Interval { every_secs }
    } else if let Some(raw_cron) = args.cron {
        let parsed = CronExpr::parse(&raw_cron)?;
        let (_, tz_name) = resolve_timezone(args.tz.as_deref())?;
        Trigger::Cron {
            expr: parsed.as_str().to_owned(),
            tz: tz_name,
        }
    } else {
        unreachable!("spec_count == 1 checked above")
    };

    let schedule = engine.add(
        trigger,
        &args.prompt,
        params.session_id.clone(),
        params.cwd.clone(),
    )?;
    serde_json::to_string_pretty(&schedule).context("failed to serialize schedule")
}

fn handle_list(engine: &ScheduleEngine, params: &ToolCallParams) -> Result<String> {
    let args: ListArgs = if params.arguments.is_null() {
        ListArgs::default()
    } else {
        serde_json::from_value(params.arguments.clone())
            .context("invalid arguments for `schedule_list`")?
    };
    let schedules = engine.list(args.include_disabled.unwrap_or(true));
    serde_json::to_string_pretty(&schedules).context("failed to serialize schedule list")
}

fn handle_cancel(engine: &ScheduleEngine, params: &ToolCallParams) -> Result<String> {
    let args: CancelArgs = serde_json::from_value(params.arguments.clone())
        .context("invalid arguments for `schedule_cancel`")?;
    let removed = engine.cancel(args.id.trim())?;
    serde_json::to_string_pretty(&json!({
        "cancelled": removed.id,
        "prompt": removed.prompt,
    }))
    .context("failed to serialize cancellation result")
}
