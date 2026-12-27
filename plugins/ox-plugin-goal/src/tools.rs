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
    state.status = new_status;
    state.last_verdict_reason = Some(summary.to_owned());
    state.push_note(format!("[{new_status}] {summary}"));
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
    }
}

fn err_result(content: impl Into<String>) -> ToolCallResult {
    ToolCallResult {
        content: content.into(),
        is_error: true,
        display: None,
        file_changes: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use ox_protocol::plugin::ToolCallParams;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        TOOL_GOAL_REPORT, TOOL_GOAL_STATUS, TOOL_GOAL_UPDATE, execute_tool_call, tool_definitions,
    };
    use crate::config::GoalConfig;
    use crate::state::{
        GoalBudgetOverrides, GoalLifecycleEffect, GoalState, GoalStatus, GoalStore,
    };

    #[test]
    fn all_goal_tools_are_deferred() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), 3);
        assert!(defs.iter().all(|def| def.deferred));
        assert!(defs[0].read_only);
        assert!(!defs[1].read_only);
        assert!(!defs[2].read_only);
    }

    #[test]
    fn status_update_and_report_mutate_session_state() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());
        let state = GoalState::new(
            "Migrate crate".to_owned(),
            &GoalConfig::default(),
            GoalBudgetOverrides::default(),
            1_700_000_000_000,
        );
        store.save("session-tool", &state).expect("save");

        let (update_res, update_effect) = execute_tool_call(
            &ToolCallParams {
                name: TOOL_GOAL_UPDATE.to_owned(),
                arguments: json!({ "note": "Completed step 1" }),
                cwd: None,
                trusted: None,
                session_id: Some("session-tool".to_owned()),
                agent_id: None,
            },
            &store,
        )
        .expect("goal_update");
        assert!(!update_res.is_error);
        assert_eq!(update_effect, GoalLifecycleEffect::None);

        let (status_res, _) = execute_tool_call(
            &ToolCallParams {
                name: TOOL_GOAL_STATUS.to_owned(),
                arguments: json!({}),
                cwd: None,
                trusted: None,
                session_id: Some("session-tool".to_owned()),
                agent_id: None,
            },
            &store,
        )
        .expect("goal_status");
        assert!(!status_res.is_error);
        assert!(status_res.content.contains("Completed step 1"));

        let (report_res, report_effect) = execute_tool_call(
            &ToolCallParams {
                name: TOOL_GOAL_REPORT.to_owned(),
                arguments: json!({ "status": "completed", "summary": "All tests green" }),
                cwd: None,
                trusted: None,
                session_id: Some("session-tool".to_owned()),
                agent_id: None,
            },
            &store,
        )
        .expect("goal_report");
        assert!(!report_res.is_error);
        assert_eq!(
            report_effect,
            GoalLifecycleEffect::Deactivated {
                session_id: "session-tool".to_owned(),
            }
        );

        let loaded = store.load("session-tool").expect("load").expect("state");
        assert_eq!(loaded.status, GoalStatus::Completed);
        assert_eq!(
            loaded.last_verdict_reason.as_deref(),
            Some("All tests green")
        );
    }
}
