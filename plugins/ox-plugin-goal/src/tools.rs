//! Deferred model tools exposed by `ox-plugin-goal`.

use anyhow::{Result, anyhow, bail};
use ox_protocol::plugin::{ToolCallParams, ToolCallResult, ToolDefinition};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::commands::format_goal_status;
use crate::state::{GoalLifecycleEffect, GoalStatus, GoalStore, now_epoch_ms, trim_non_empty};

/// Tool name for inspecting the active session goal.
pub const TOOL_GOAL_STATUS: &str = "goal_status";

/// Tool name for recording a progress note on the active session goal.
pub const TOOL_GOAL_UPDATE: &str = "goal_update";

/// Tool name for reporting a terminal goal outcome.
pub const TOOL_GOAL_REPORT: &str = "goal_report";

/// Returns the deferred [`ToolDefinition`] list advertised by `ox-plugin-goal`.
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: TOOL_GOAL_STATUS.to_owned(),
            description: "Inspect the current session's goal objective, status, budget usage, and progress notes.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {},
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
            name: TOOL_GOAL_UPDATE.to_owned(),
            description: "Record a concise progress note on the current session's goal for subsequent verification rounds.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "note": {
                        "type": "string",
                        "description": "Concise factual progress update or milestone achieved."
                    }
                },
                "required": ["note"],
                "additionalProperties": false
            }),
            deferred: true,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("note".to_owned()),
        },
        ToolDefinition {
            name: TOOL_GOAL_REPORT.to_owned(),
            description: "Report a terminal outcome (completed, blocked, or impossible) for the current session's goal.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "enum": ["completed", "blocked", "impossible"],
                        "description": "Terminal status to record for the session goal."
                    },
                    "summary": {
                        "type": "string",
                        "description": "Factual summary explaining why the goal is completed, blocked, or impossible."
                    }
                },
                "required": ["status", "summary"],
                "additionalProperties": false
            }),
            deferred: true,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("status".to_owned()),
        },
    ]
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalUpdateArgs {
    note: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TerminalReportStatus {
    Completed,
    Blocked,
    Impossible,
}

impl TerminalReportStatus {
    const fn into_goal_status(self) -> GoalStatus {
        match self {
            Self::Completed => GoalStatus::Completed,
            Self::Blocked => GoalStatus::Blocked,
            Self::Impossible => GoalStatus::Impossible,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalReportArgs {
    status: TerminalReportStatus,
    summary: String,
}

/// Dispatches a `tool/call` request for one of the goal tools.
pub fn execute_tool_call(
    params: &ToolCallParams,
    store: &GoalStore,
) -> Result<(ToolCallResult, GoalLifecycleEffect)> {
    let tool_name = &params.name;
    let session_id = trim_non_empty(params.session_id.as_deref())
        .ok_or_else(|| anyhow!("tool `{tool_name}` requires an active session_id"))?;

    match params.name.as_str() {
        TOOL_GOAL_STATUS => tool_status(session_id, store),
        TOOL_GOAL_UPDATE => tool_update(session_id, &params.arguments, store),
        TOOL_GOAL_REPORT => tool_report(session_id, &params.arguments, store),
        other => bail!("unknown tool `{other}`"),
    }
}

fn tool_status(
    session_id: &str,
    store: &GoalStore,
) -> Result<(ToolCallResult, GoalLifecycleEffect)> {
    let content = match store.load(session_id)? {
        Some(state) => format_goal_status(&state, now_epoch_ms()),
        None => "No goal is configured for this session.".to_owned(),
    };
    Ok((ok_result(content), GoalLifecycleEffect::None))
}

fn tool_update(
    session_id: &str,
    arguments: &Value,
    store: &GoalStore,
) -> Result<(ToolCallResult, GoalLifecycleEffect)> {
    let args: GoalUpdateArgs = serde_json::from_value(arguments.clone())
        .map_err(|err| anyhow!("invalid goal_update arguments: {err}"))?;
    let note = args.note.trim();
    if note.is_empty() {
        return Ok((
            err_result("goal_update `note` must not be empty."),
            GoalLifecycleEffect::None,
        ));
    }

    let Some(mut state) = store.load(session_id)? else {
        return Ok((
            err_result("No goal is configured for this session."),
            GoalLifecycleEffect::None,
        ));
    };
    state.push_note(note.to_owned());
    store.save(session_id, &state)?;
    let total = state.progress_notes.len();
    Ok((
        ok_result(format!("Recorded progress note ({total} total).")),
        GoalLifecycleEffect::None,
    ))
}

fn tool_report(
    session_id: &str,
    arguments: &Value,
    store: &GoalStore,
) -> Result<(ToolCallResult, GoalLifecycleEffect)> {
    let args: GoalReportArgs = serde_json::from_value(arguments.clone())
        .map_err(|err| anyhow!("invalid goal_report arguments: {err}"))?;
    let summary = args.summary.trim();
    if summary.is_empty() {
        return Ok((
            err_result("goal_report `summary` must not be empty."),
            GoalLifecycleEffect::None,
        ));
    }

    let Some(mut state) = store.load(session_id)? else {
        return Ok((
            err_result("No goal is configured for this session."),
            GoalLifecycleEffect::None,
        ));
    };
    let was_active = state.status.is_active();
    let new_status = args.status.into_goal_status();
    state.mark_terminal(
        new_status,
        summary.to_owned(),
        format!("[{new_status}] {summary}"),
        now_epoch_ms(),
    );
    store.save(session_id, &state)?;
    let effect = if was_active {
        GoalLifecycleEffect::Deactivated {
            session_id: session_id.to_owned(),
        }
    } else {
        GoalLifecycleEffect::None
    };
    Ok((
        ok_result(format!("Goal marked `{new_status}`: {summary}")),
        effect,
    ))
}

fn ok_result(content: String) -> ToolCallResult {
    ToolCallResult {
        content,
        is_error: false,
        display: None,
        file_changes: Vec::new(),
        context_tags: Vec::new(),
    }
}

fn err_result(content: impl Into<String>) -> ToolCallResult {
    ToolCallResult {
        content: content.into(),
        is_error: true,
        display: None,
        file_changes: Vec::new(),
        context_tags: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use ox_protocol::plugin::ToolCallParams;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{TOOL_GOAL_REPORT, TOOL_GOAL_STATUS, TOOL_GOAL_UPDATE, execute_tool_call};
    use crate::config::GoalConfig;
    use crate::state::{
        GoalBudgetOverrides, GoalLifecycleEffect, GoalState, GoalStatus, GoalStore,
    };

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

    #[test]
    fn rejects_missing_session_unknown_tool_blank_inputs_and_absent_goal() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());

        assert!(execute_tool_call(&call(TOOL_GOAL_STATUS, json!({}), None), &store).is_err());
        assert!(execute_tool_call(&call("unknown_tool", json!({}), Some("s1")), &store).is_err());

        let (absent_status, _) =
            execute_tool_call(&call(TOOL_GOAL_STATUS, json!({}), Some("s1")), &store)
                .expect("status without goal");
        assert!(!absent_status.is_error);
        assert!(absent_status.content.contains("No goal is configured"));

        let (blank_note, _) = execute_tool_call(
            &call(TOOL_GOAL_UPDATE, json!({ "note": "   " }), Some("s1")),
            &store,
        )
        .expect("blank note");
        assert!(blank_note.is_error);

        let (absent_update, _) = execute_tool_call(
            &call(TOOL_GOAL_UPDATE, json!({ "note": "step 1" }), Some("s1")),
            &store,
        )
        .expect("update without goal");
        assert!(absent_update.is_error);

        let (blank_summary, _) = execute_tool_call(
            &call(
                TOOL_GOAL_REPORT,
                json!({ "status": "blocked", "summary": "  " }),
                Some("s1"),
            ),
            &store,
        )
        .expect("blank summary");
        assert!(blank_summary.is_error);

        let (absent_report, effect) = execute_tool_call(
            &call(
                TOOL_GOAL_REPORT,
                json!({ "status": "impossible", "summary": "cannot proceed" }),
                Some("s1"),
            ),
            &store,
        )
        .expect("report without goal");
        assert!(absent_report.is_error);
        assert_eq!(effect, GoalLifecycleEffect::None);
    }

    #[test]
    fn goal_report_freezes_elapsed_time_and_goal_status_keeps_heading() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());
        let state = GoalState::new(
            "Ship tools".to_owned(),
            &GoalConfig::default(),
            GoalBudgetOverrides::default(),
            1_000,
        );
        store.save("s1", &state).expect("save active");

        let (status_res, _) =
            execute_tool_call(&call(TOOL_GOAL_STATUS, json!({}), Some("s1")), &store)
                .expect("tool status");
        assert!(!status_res.is_error);
        assert!(status_res.content.starts_with("## Goal Status\n\n"));

        let (report_res, effect) = execute_tool_call(
            &call(
                TOOL_GOAL_REPORT,
                json!({ "status": "completed", "summary": "Done" }),
                Some("s1"),
            ),
            &store,
        )
        .expect("tool report");
        assert!(!report_res.is_error);
        assert_eq!(
            effect,
            GoalLifecycleEffect::Deactivated {
                session_id: "s1".to_owned()
            }
        );

        let persisted = store.load("s1").expect("load").expect("state");
        assert_eq!(persisted.status, GoalStatus::Completed);
        let ended_at_ms = persisted
            .ended_at_ms
            .expect("tool_report must stamp ended_at_ms");
        assert_eq!(
            persisted.elapsed_secs(ended_at_ms + 3_600_000),
            persisted.elapsed_secs(ended_at_ms)
        );
    }
}
