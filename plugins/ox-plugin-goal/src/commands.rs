//! `/goal` slash command parsing and execution.

use std::fmt::Write as _;

use anyhow::{Result, anyhow, bail};
use ox_protocol::plugin::{
    CommandInvokeParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode,
};

use crate::config::GoalConfig;
use crate::state::{GoalState, GoalStatus, GoalStore, now_epoch_ms};

/// Slash command name advertised by `ox-plugin-goal`.
pub const GOAL_COMMAND_NAME: &str = "goal";

/// Parsed `/goal` subcommand.
#[derive(Debug, Clone, PartialEq)]
pub enum GoalCommand {
    /// Show the current session's goal status.
    Status,
    /// Pause the active session goal.
    Pause,
    /// Resume a paused session goal.
    Resume,
    /// Clear the current session goal.
    Clear,
    /// Start a new active goal with optional inline budget overrides.
    Start {
        /// Natural-language goal objective.
        objective: String,
        /// Optional round limit override (`--max-rounds`).
        max_rounds: Option<u32>,
        /// Optional wall-clock duration override in seconds (`--max-hours`).
        max_duration_secs: Option<u64>,
        /// Optional cumulative cost cap override in USD (`--max-cost`).
        max_cost_usd: Option<f64>,
    },
}

/// Side effect produced by executing a `/goal` command or tool so the server can update notices
/// and standing hook state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalLifecycleEffect {
    /// No active-goal state change.
    None,
    /// Session goal is now active.
    Activated {
        /// Session identifier.
        session_id: String,
        /// Goal start timestamp in epoch milliseconds.
        started_at_ms: i64,
        /// Rounds started so far.
        rounds_started: u32,
        /// Configured round budget.
        max_rounds: u32,
    },
    /// Session goal is no longer active (paused, cleared, or terminated).
    Deactivated {
        /// Session identifier.
        session_id: String,
    },
}

/// Returns the [`PluginCommand`] declaration for `/goal`.
pub fn goal_command_spec() -> PluginCommand {
    PluginCommand {
        name: GOAL_COMMAND_NAME.to_owned(),
        description: "Manage a per-session autonomous goal loop".to_owned(),
        default_keybinding: None,
        arguments: vec![PluginCommandArg {
            name: "action".to_owned(),
            description: Some(
                "status | pause | resume | clear | <objective> [--max-rounds N] [--max-hours H] [--max-cost USD]"
                    .to_owned(),
            ),
            required: false,
        }],
    }
}

/// Parses raw `/goal` arguments into a [`GoalCommand`].
pub fn parse_goal_command(raw_args: &str) -> Result<GoalCommand> {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
        return Ok(GoalCommand::Status);
    }
    if trimmed.eq_ignore_ascii_case("pause") {
        return Ok(GoalCommand::Pause);
    }
    if trimmed.eq_ignore_ascii_case("resume") {
        return Ok(GoalCommand::Resume);
    }
    if trimmed.eq_ignore_ascii_case("clear") {
        return Ok(GoalCommand::Clear);
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut objective_parts = Vec::new();
    let mut max_rounds: Option<u32> = None;
    let mut max_duration_secs: Option<u64> = None;
    let mut max_cost_usd: Option<f64> = None;

    let mut idx = 0usize;
    while idx < tokens.len() {
        let token = tokens[idx];
        if let Some(val) = token.strip_prefix("--max-rounds=") {
            max_rounds = Some(parse_positive_u32("--max-rounds", val)?);
        } else if token == "--max-rounds" {
            idx += 1;
            let val = tokens
                .get(idx)
                .copied()
                .ok_or_else(|| anyhow!("--max-rounds requires a positive integer value"))?;
            max_rounds = Some(parse_positive_u32("--max-rounds", val)?);
        } else if let Some(val) = token.strip_prefix("--max-hours=") {
            max_duration_secs = Some(parse_positive_hours_to_secs("--max-hours", val)?);
        } else if token == "--max-hours" {
            idx += 1;
            let val = tokens
                .get(idx)
                .copied()
                .ok_or_else(|| anyhow!("--max-hours requires a positive number"))?;
            max_duration_secs = Some(parse_positive_hours_to_secs("--max-hours", val)?);
        } else if let Some(val) = token.strip_prefix("--max-cost=") {
            max_cost_usd = Some(parse_non_negative_f64("--max-cost", val)?);
        } else if token == "--max-cost" {
            idx += 1;
            let val = tokens
                .get(idx)
                .copied()
                .ok_or_else(|| anyhow!("--max-cost requires a non-negative USD amount"))?;
            max_cost_usd = Some(parse_non_negative_f64("--max-cost", val)?);
        } else {
            objective_parts.push(token);
        }
        idx += 1;
    }

    let objective = objective_parts.join(" ");
    if objective.is_empty() {
        bail!(
            "usage: /goal [status | pause | resume | clear | <objective> [--max-rounds N] [--max-hours H] [--max-cost USD]]"
        );
    }

    Ok(GoalCommand::Start {
        objective,
        max_rounds,
        max_duration_secs,
        max_cost_usd,
    })
}

/// Executes a `/goal` command invocation against `store` and `config`.
pub fn execute_goal_command(
    params: &CommandInvokeParams,
    config: &GoalConfig,
    store: &GoalStore,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let session_id = params
        .context
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("cannot manage a goal without an active session_id"))?;

    let command = parse_goal_command(&params.args)?;
    let now_ms = now_epoch_ms();

    match command {
        GoalCommand::Status => cmd_status(session_id, store, now_ms),
        GoalCommand::Pause => cmd_pause(session_id, store),
        GoalCommand::Resume => cmd_resume(session_id, store),
        GoalCommand::Clear => cmd_clear(session_id, store),
        GoalCommand::Start {
            objective,
            max_rounds,
            max_duration_secs,
            max_cost_usd,
        } => cmd_start(
            session_id,
            &objective,
            config,
            store,
            max_rounds,
            max_duration_secs,
            max_cost_usd,
            now_ms,
        ),
    }
}

fn cmd_status(
    session_id: &str,
    store: &GoalStore,
    now_ms: i64,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let content = match store.load(session_id)? {
        Some(ref goal) => format_goal_status(goal, now_ms),
        None => {
            "No goal is configured for this session. Start one with `/goal <objective>`.".to_owned()
        }
    };
    Ok((
        PluginCommandOutput {
            content,
            description: Some("Session goal status".to_owned()),
            mode: PluginCommandOutputMode::Markdown,
            view: None,
            manifest: None,
        },
        GoalLifecycleEffect::None,
    ))
}

fn cmd_pause(
    session_id: &str,
    store: &GoalStore,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let Some(mut state) = store.load(session_id)? else {
        return Ok((
            system_output("No goal is configured for this session."),
            GoalLifecycleEffect::None,
        ));
    };
    if state.status != GoalStatus::Active {
        let status = state.status;
        return Ok((
            system_output(format!("Goal is already `{status}`.")),
            GoalLifecycleEffect::None,
        ));
    }
    state.status = GoalStatus::Paused;
    store.save(session_id, &state)?;
    Ok((
        system_output(format!(
            "Goal paused ({}/{} rounds). Resume with `/goal resume`.",
            state.rounds_started, state.max_rounds
        )),
        GoalLifecycleEffect::Deactivated {
            session_id: session_id.to_owned(),
        },
    ))
}

fn cmd_resume(
    session_id: &str,
    store: &GoalStore,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let Some(mut state) = store.load(session_id)? else {
        return Ok((
            system_output("No goal is configured for this session."),
            GoalLifecycleEffect::None,
        ));
    };
    if state.status == GoalStatus::Active {
        return Ok((
            system_output("Goal is already active."),
            GoalLifecycleEffect::None,
        ));
    }
    if state.status.is_terminal() {
        let status = state.status;
        return Ok((
            system_output(format!(
                "Goal is `{status}` and cannot be resumed. Start a new goal with `/goal <objective>`."
            )),
            GoalLifecycleEffect::None,
        ));
    }
    state.status = GoalStatus::Active;
    state.consecutive_errors = 0;
    store.save(session_id, &state)?;
    let effect = GoalLifecycleEffect::Activated {
        session_id: session_id.to_owned(),
        started_at_ms: state.started_at_ms,
        rounds_started: state.rounds_started,
        max_rounds: state.max_rounds,
    };
    let objective = &state.objective;
    let content = format!(
        "Resume working on the active session goal: {objective}\n\nCheck `goal_status` if you need a reminder of prior progress notes."
    );
    Ok((
        PluginCommandOutput {
            content,
            description: Some("Resume active goal".to_owned()),
            mode: PluginCommandOutputMode::Prompt,
            view: None,
            manifest: None,
        },
        effect,
    ))
}

fn cmd_clear(
    session_id: &str,
    store: &GoalStore,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let removed = store.delete(session_id)?;
    let message = if removed {
        "Cleared the session goal."
    } else {
        "No goal was configured for this session."
    };
    Ok((
        system_output(message),
        GoalLifecycleEffect::Deactivated {
            session_id: session_id.to_owned(),
        },
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "keeps inline budget overrides explicit without a single-use parameter wrapper"
)]
fn cmd_start(
    session_id: &str,
    objective: &str,
    config: &GoalConfig,
    store: &GoalStore,
    max_rounds: Option<u32>,
    max_duration_secs: Option<u64>,
    max_cost_usd: Option<f64>,
    now_ms: i64,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let state = GoalState::new(
        objective.to_owned(),
        config,
        max_rounds,
        max_duration_secs,
        max_cost_usd,
        now_ms,
    );
    store.save(session_id, &state)?;

    let effect = GoalLifecycleEffect::Activated {
        session_id: session_id.to_owned(),
        started_at_ms: state.started_at_ms,
        rounds_started: state.rounds_started,
        max_rounds: state.max_rounds,
    };
    let budget = format_budget_summary(&state);
    let content = format!(
        "Work toward the following session goal until it is verified complete ({budget}):\n\n{objective}"
    );
    Ok((
        PluginCommandOutput {
            content,
            description: Some("Start session goal loop".to_owned()),
            mode: PluginCommandOutputMode::Prompt,
            view: None,
            manifest: None,
        },
        effect,
    ))
}

/// Formats a human-readable Markdown status report for `state`.
pub fn format_goal_status(state: &GoalState, now_ms: i64) -> String {
    let elapsed = format_duration(state.elapsed_secs(now_ms));
    let max_duration = format_duration(state.max_duration_secs);
    let cost = match state.max_cost_usd {
        Some(cap) => format!("${:.4} / ${cap:.4}", state.cumulative_cost_usd),
        None => format!("${:.4}", state.cumulative_cost_usd),
    };

    let mut out = String::new();
    _ = writeln!(out, "## Goal Status");
    _ = writeln!(out);
    _ = writeln!(out, "- **Status**: `{}`", state.status);
    _ = writeln!(out, "- **Objective**: {}", state.objective);
    _ = writeln!(
        out,
        "- **Rounds**: {} / {}",
        state.rounds_started, state.max_rounds
    );
    _ = writeln!(out, "- **Elapsed**: {elapsed} / {max_duration}");
    _ = writeln!(out, "- **Cost**: {cost}");
    if let Some(reason) = &state.last_verdict_reason {
        _ = writeln!(out, "- **Last verdict**: {reason}");
    }
    if !state.progress_notes.is_empty() {
        _ = writeln!(out);
        _ = writeln!(out, "### Progress Notes");
        _ = writeln!(out);
        for note in &state.progress_notes {
            _ = writeln!(out, "- {note}");
        }
    }
    out.trim_end().to_owned()
}

fn format_budget_summary(state: &GoalState) -> String {
    let mut parts = vec![
        format!("max {} rounds", state.max_rounds),
        format!("max {}", format_duration(state.max_duration_secs)),
    ];
    if let Some(cap) = state.max_cost_usd {
        parts.push(format!("max ${cap:.2}"));
    }
    parts.join(", ")
}

fn format_duration(secs: u64) -> String {
    let hours = secs / 3_600;
    let mins = (secs % 3_600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {rem}s")
    } else {
        format!("{rem}s")
    }
}

fn system_output(message: impl Into<String>) -> PluginCommandOutput {
    PluginCommandOutput {
        content: message.into(),
        description: None,
        mode: PluginCommandOutputMode::System,
        view: None,
        manifest: None,
    }
}

fn parse_positive_u32(flag: &str, raw: &str) -> Result<u32> {
    let parsed: u32 = raw
        .parse()
        .map_err(|_| anyhow!("{flag} must be a positive integer, got `{raw}`"))?;
    if parsed == 0 {
        bail!("{flag} must be at least 1");
    }
    Ok(parsed)
}

fn parse_positive_hours_to_secs(flag: &str, raw: &str) -> Result<u64> {
    let hours: f64 = raw
        .parse()
        .map_err(|_| anyhow!("{flag} must be a positive number of hours, got `{raw}`"))?;
    if !hours.is_finite() || hours <= 0.0 {
        bail!("{flag} must be a positive finite number");
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "hours is validated finite and positive, clamped to u64 range"
    )]
    let secs = (hours * 3_600.0).round().clamp(1.0, 1e12) as u64;
    Ok(secs)
}

fn parse_non_negative_f64(flag: &str, raw: &str) -> Result<f64> {
    let value: f64 = raw
        .parse()
        .map_err(|_| anyhow!("{flag} must be a non-negative number, got `{raw}`"))?;
    if !value.is_finite() || value < 0.0 {
        bail!("{flag} must be a finite non-negative number");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use ox_protocol::plugin::{CommandInvokeParams, PluginCommandContext, PluginCommandOutputMode};
    use tempfile::TempDir;

    use crate::config::GoalConfig;
    use crate::state::{GoalStatus, GoalStore};

    use super::{
        GOAL_COMMAND_NAME, GoalCommand, GoalLifecycleEffect, execute_goal_command,
        parse_goal_command,
    };

    fn invoke(args: &str, session_id: Option<&str>) -> CommandInvokeParams {
        CommandInvokeParams {
            name: GOAL_COMMAND_NAME.to_owned(),
            args: args.to_owned(),
            context: PluginCommandContext {
                session_id: session_id.map(str::to_owned),
                ..PluginCommandContext::default()
            },
            trusted: None,
        }
    }

    #[test]
    fn parses_subcommands_and_inline_budget_flags() {
        assert_eq!(parse_goal_command("").expect("empty"), GoalCommand::Status);
        assert_eq!(
            parse_goal_command("status").expect("status"),
            GoalCommand::Status
        );
        assert_eq!(
            parse_goal_command("pause").expect("pause"),
            GoalCommand::Pause
        );
        assert_eq!(
            parse_goal_command("resume").expect("resume"),
            GoalCommand::Resume
        );
        assert_eq!(
            parse_goal_command("clear").expect("clear"),
            GoalCommand::Clear
        );

        assert_eq!(
            parse_goal_command("Fix all warnings --max-rounds 15 --max-hours=2.5 --max-cost 3.25")
                .expect("start with flags"),
            GoalCommand::Start {
                objective: "Fix all warnings".to_owned(),
                max_rounds: Some(15),
                max_duration_secs: Some(9_000),
                max_cost_usd: Some(3.25),
            }
        );

        assert!(parse_goal_command("--max-rounds 0 Fix").is_err());
        assert!(parse_goal_command("--max-hours -1 Fix").is_err());
        assert!(parse_goal_command("--max-cost -0.5 Fix").is_err());
        assert!(parse_goal_command("--max-rounds 5").is_err());
    }

    #[test]
    fn executes_full_goal_command_lifecycle() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());
        let config = GoalConfig::default();

        let (start_out, start_effect) = execute_goal_command(
            &invoke(
                "Ship feature X --max-rounds 10 --max-cost 4.0",
                Some("session-1"),
            ),
            &config,
            &store,
        )
        .expect("start");
        assert_eq!(start_out.mode, PluginCommandOutputMode::Prompt);
        assert!(start_out.content.contains("Ship feature X"));
        assert!(matches!(
            start_effect,
            GoalLifecycleEffect::Activated { max_rounds: 10, .. }
        ));

        let (status_out, _) =
            execute_goal_command(&invoke("status", Some("session-1")), &config, &store)
                .expect("status");
        assert_eq!(status_out.mode, PluginCommandOutputMode::Markdown);
        assert!(status_out.content.contains("Ship feature X"));
        assert!(status_out.content.contains("`active`"));

        let (pause_out, pause_effect) =
            execute_goal_command(&invoke("pause", Some("session-1")), &config, &store)
                .expect("pause");
        assert_eq!(pause_out.mode, PluginCommandOutputMode::System);
        assert!(matches!(
            pause_effect,
            GoalLifecycleEffect::Deactivated { .. }
        ));
        assert_eq!(
            store
                .load("session-1")
                .expect("load")
                .expect("state")
                .status,
            GoalStatus::Paused
        );

        let (resume_out, resume_effect) =
            execute_goal_command(&invoke("resume", Some("session-1")), &config, &store)
                .expect("resume");
        assert_eq!(resume_out.mode, PluginCommandOutputMode::Prompt);
        assert!(matches!(
            resume_effect,
            GoalLifecycleEffect::Activated { .. }
        ));
        assert_eq!(
            store
                .load("session-1")
                .expect("load")
                .expect("state")
                .status,
            GoalStatus::Active
        );

        let (clear_out, clear_effect) =
            execute_goal_command(&invoke("clear", Some("session-1")), &config, &store)
                .expect("clear");
        assert_eq!(clear_out.mode, PluginCommandOutputMode::System);
        assert!(matches!(
            clear_effect,
            GoalLifecycleEffect::Deactivated { .. }
        ));
        assert_eq!(store.load("session-1").expect("load"), None);
    }
}
