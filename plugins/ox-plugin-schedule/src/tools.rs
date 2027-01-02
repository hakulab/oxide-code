//! Deferred model tools for on-demand self-scheduling.

use anyhow::{Context as _, Result, anyhow, bail};
use jiff::Timestamp;
use ox_protocol::plugin::{ToolCallParams, ToolCallResult, ToolDefinition};
use serde::Deserialize;
use serde_json::json;

use crate::cron::{CronExpr, resolve_timezone};
use crate::engine::{ScheduleEngine, checked_add_secs_ms};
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
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("prompt".to_owned()),
        },
        ToolDefinition {
            name: "schedule_list".to_owned(),
            description: "List scheduled timers and cron jobs belonging to this session.".to_owned(),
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
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        },
        ToolDefinition {
            name: "schedule_cancel".to_owned(),
            description: "Cancel and remove a scheduled timer or cron job belonging to this session by ID.".to_owned(),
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
            parallel_safe: false,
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
            context_tags: Vec::new(),
        },
        Err(err) => ToolCallResult {
            content: format!("{err:#}"),
            is_error: true,
            display: None,
            file_changes: Vec::new(),
            context_tags: Vec::new(),
        },
    }
}

fn require_session_id<'a>(params: &'a ToolCallParams, tool_name: &str) -> Result<&'a str> {
    params
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .with_context(|| format!("`{tool_name}` requires a non-empty `session_id`"))
}

fn handle_create(engine: &ScheduleEngine, params: &ToolCallParams) -> Result<String> {
    let session_id = require_session_id(params, "schedule_create")?;
    let args: CreateArgs = serde_json::from_value(params.arguments.clone())
        .context("invalid arguments for `schedule_create`")?;

    let trigger = match (args.in_secs, args.fire_at, args.every_secs, args.cron) {
        (Some(secs), None, None, None) => {
            if secs == 0 {
                bail!("`in_secs` must be >= 1");
            }
            Trigger::OneShot {
                fire_at_ms: checked_add_secs_ms(engine.now_ms(), secs)?,
            }
        }

        (None, Some(raw_ts), None, None) => {
            let ts: Timestamp = raw_ts
                .trim()
                .parse()
                .with_context(|| format!("invalid ISO-8601 `fire_at` timestamp `{raw_ts}`"))?;
            Trigger::OneShot {
                fire_at_ms: ts.as_millisecond(),
            }
        }

        (None, None, Some(every_secs), None) => Trigger::Interval { every_secs },

        (None, None, None, Some(raw_cron)) => {
            let parsed = CronExpr::parse(&raw_cron)?;
            let (_, tz_name) = resolve_timezone(args.tz.as_deref())?;
            Trigger::Cron {
                expr: parsed.as_str().to_owned(),
                tz: tz_name,
            }
        }

        _ => bail!("exactly one of `in_secs`, `fire_at`, `every_secs`, or `cron` must be provided"),
    };

    let schedule = engine.add(
        trigger,
        &args.prompt,
        Some(session_id.to_owned()),
        params.cwd.clone(),
    )?;
    serde_json::to_string_pretty(&schedule).context("failed to serialize schedule")
}

fn handle_list(engine: &ScheduleEngine, params: &ToolCallParams) -> Result<String> {
    let session_id = require_session_id(params, "schedule_list")?;
    let args: ListArgs = if params.arguments.is_null() {
        ListArgs::default()
    } else {
        serde_json::from_value(params.arguments.clone())
            .context("invalid arguments for `schedule_list`")?
    };
    let schedules = engine.list_for_session(session_id, args.include_disabled.unwrap_or(true));
    serde_json::to_string_pretty(&schedules).context("failed to serialize schedule list")
}

fn handle_cancel(engine: &ScheduleEngine, params: &ToolCallParams) -> Result<String> {
    let session_id = require_session_id(params, "schedule_cancel")?;
    let args: CancelArgs = serde_json::from_value(params.arguments.clone())
        .context("invalid arguments for `schedule_cancel`")?;
    let removed = engine.cancel_for_session(args.id.trim(), session_id)?;
    serde_json::to_string_pretty(&json!({
        "cancelled": removed.id,
        "prompt": removed.prompt,
    }))
    .context("failed to serialize cancellation result")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ox_protocol::plugin::ToolCallParams;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::handle_tool_call;
    use crate::engine::ScheduleEngine;
    use crate::engine::test_support::{MockSink, TestClock};

    fn call(name: &str, arguments: Value, session_id: Option<&str>) -> ToolCallParams {
        ToolCallParams {
            name: name.to_owned(),
            arguments,
            cwd: None,
            trusted: None,
            session_id: session_id.map(str::to_owned),
            agent_id: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn create_validates_all_trigger_variants_and_rejects_invalid_inputs() {
        let dir = TempDir::new().expect("tempdir");
        let engine = ScheduleEngine::load(
            dir.path().join("schedules.json"),
            TestClock::new("2026-06-01T10:00:00Z"),
            Arc::new(MockSink::default()),
            0,
        )
        .expect("load engine");

        for args in [
            json!({ "prompt": "One-shot rel", "in_secs": 30 }),
            json!({ "prompt": "One-shot abs", "fire_at": "2026-06-01T11:00:00Z" }),
            json!({ "prompt": "Interval", "every_secs": 120 }),
            json!({ "prompt": "Cron", "cron": "0 9 * * *", "tz": "UTC" }),
        ] {
            let res = handle_tool_call(&engine, &call("schedule_create", args, Some("session-a")));
            assert!(!res.is_error, "expected ok, got: {}", res.content);
        }

        for bad_args in [
            json!({ "prompt": "Missing trigger" }),
            json!({ "prompt": "Two triggers", "in_secs": 10, "every_secs": 10 }),
            json!({ "prompt": "Zero in_secs", "in_secs": 0 }),
            json!({ "prompt": "Past fire_at", "fire_at": "2020-01-01T00:00:00Z" }),
            json!({ "prompt": "Bad cron", "cron": "bad" }),
        ] {
            let res = handle_tool_call(
                &engine,
                &call("schedule_create", bad_args, Some("session-a")),
            );
            assert!(res.is_error);
        }

        // Missing or blank session_id must be rejected on all tools.
        for tool in ["schedule_create", "schedule_list", "schedule_cancel"] {
            for sid in [None, Some(""), Some("   ")] {
                let res = handle_tool_call(&engine, &call(tool, json!({}), sid));
                assert!(res.is_error, "expected error for {tool} with {sid:?}");
                assert!(res.content.contains("session_id"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn list_and_cancel_enforce_session_isolation_and_include_disabled_filter() {
        let dir = TempDir::new().expect("tempdir");
        let engine = ScheduleEngine::load(
            dir.path().join("schedules.json"),
            TestClock::new("2026-06-01T10:00:00Z"),
            Arc::new(MockSink::default()),
            0,
        )
        .expect("load engine");

        let a1 = handle_tool_call(
            &engine,
            &call(
                "schedule_create",
                json!({ "prompt": "A active", "every_secs": 60 }),
                Some("session-a"),
            ),
        );
        let a2 = handle_tool_call(
            &engine,
            &call(
                "schedule_create",
                json!({ "prompt": "A paused", "every_secs": 60 }),
                Some("session-a"),
            ),
        );
        let b1 = handle_tool_call(
            &engine,
            &call(
                "schedule_create",
                json!({ "prompt": "B secret", "every_secs": 60 }),
                Some("session-b"),
            ),
        );
        assert!(!a1.is_error && !a2.is_error && !b1.is_error);
        _ = engine.pause("schedule-2").expect("pause schedule-2");

        // Session A sees only its own schedules, and `include_disabled: false` excludes paused.
        let list_all_a = handle_tool_call(
            &engine,
            &call("schedule_list", json!({}), Some("session-a")),
        );
        let all_a: Vec<Value> = serde_json::from_str(&list_all_a.content).expect("json");
        assert_eq!(all_a.len(), 2);

        let list_active_a = handle_tool_call(
            &engine,
            &call(
                "schedule_list",
                json!({ "include_disabled": false }),
                Some("session-a"),
            ),
        );
        let active_a: Vec<Value> = serde_json::from_str(&list_active_a.content).expect("json");
        assert_eq!(active_a.len(), 1);
        assert_eq!(active_a[0]["id"], "schedule-1");

        // Session A cannot cancel Session B's schedule.
        let cross_cancel = handle_tool_call(
            &engine,
            &call(
                "schedule_cancel",
                json!({ "id": "schedule-3" }),
                Some("session-a"),
            ),
        );
        assert!(cross_cancel.is_error);

        // Session B still owns and can cancel schedule-3.
        let own_cancel = handle_tool_call(
            &engine,
            &call(
                "schedule_cancel",
                json!({ "id": "schedule-3" }),
                Some("session-b"),
            ),
        );
        assert!(!own_cancel.is_error);
    }
}
