//! `/goal` slash command parsing and execution.

use std::fmt::Write as _;

use anyhow::{Result, anyhow, bail};
use indoc::{formatdoc, writedoc};
use ox_protocol::plugin::{
    CommandInvokeParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode,
};

use crate::config::GoalConfig;
use crate::state::{
    GoalBudgetOverrides, GoalLifecycleEffect, GoalState, GoalStatus, GoalStore, now_epoch_ms,
    trim_non_empty,
};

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
        /// Optional inline budget overrides.
        overrides: GoalBudgetOverrides,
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
        inline_trigger: None,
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
    let mut overrides = GoalBudgetOverrides::default();

    let mut idx = 0usize;
    while idx < tokens.len() {
        let token = tokens[idx];
        let (flag, inline_val) = match token.split_once('=') {
            Some((name, val)) if name.starts_with("--max-") => (name, Some(val)),
            _ => (token, None),
        };
        match flag {
            "--max-rounds" => {
                let val = take_flag_value(
                    flag,
                    inline_val,
                    &tokens,
                    &mut idx,
                    "a positive integer value",
                )?;
                overrides.max_rounds = Some(parse_positive_u32(flag, val)?);
            }
            "--max-hours" => {
                let val =
                    take_flag_value(flag, inline_val, &tokens, &mut idx, "a positive number")?;
                overrides.max_duration_secs = Some(parse_positive_hours_to_secs(flag, val)?);
            }
            "--max-cost" => {
                let val = take_flag_value(
                    flag,
                    inline_val,
                    &tokens,
                    &mut idx,
                    "a non-negative USD amount",
                )?;
                overrides.max_cost_usd = Some(parse_non_negative_f64(flag, val)?);
            }
            _ => objective_parts.push(token),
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
        overrides,
    })
}

fn take_flag_value<'a>(
    flag: &str,
    inline_val: Option<&'a str>,
    tokens: &[&'a str],
    idx: &mut usize,
    expected: &str,
) -> Result<&'a str> {
    if let Some(val) = inline_val {
        return Ok(val);
    }
    *idx += 1;
    tokens
        .get(*idx)
        .copied()
        .ok_or_else(|| anyhow!("{flag} requires {expected}"))
}

/// Executes a `/goal` command invocation against `store` and `config`.
pub(crate) fn execute_goal_command(
    params: &CommandInvokeParams,
    config: &GoalConfig,
    store: &GoalStore,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let session_id = trim_non_empty(params.context.session_id.as_deref())
        .ok_or_else(|| anyhow!("cannot manage a goal without an active session_id"))?;

    match parse_goal_command(&params.args)? {
        GoalCommand::Status => cmd_status(session_id, store),
        GoalCommand::Pause => cmd_pause(session_id, store),
        GoalCommand::Resume => cmd_resume(session_id, store),
        GoalCommand::Clear => cmd_clear(session_id, store),
        GoalCommand::Start {
            objective,
            overrides,
        } => cmd_start(session_id, &objective, config, store, overrides),
    }
}

fn cmd_status(
    session_id: &str,
    store: &GoalStore,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let content = match store.load(session_id)? {
        Some(ref goal) => format_goal_status_sections(goal, now_epoch_ms(), false),
        None => {
            "No goal is configured for this session. Start one with `/goal <objective>`.".to_owned()
        }
    };
    Ok((
        PluginCommandOutput {
            content,
            description: Some("Goal Status".to_owned()),
            mode: PluginCommandOutputMode::Markdown,
            view: None,
            manifest: None,
            context_tags: Vec::new(),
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
    let rounds_started = state.rounds_started;
    let rounds_label = match state.max_rounds {
        Some(cap) => format!("{rounds_started}/{cap} rounds"),
        None => format!("round {rounds_started}"),
    };
    Ok((
        system_output(format!(
            "Goal paused ({rounds_label}). Resume with `/goal resume`."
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
    let content = formatdoc! {"
        Resume working on the active session goal: {objective}

        Check `goal_status` if you need a reminder of prior progress notes."
    };
    Ok((
        PluginCommandOutput {
            content,
            description: Some("Resume active goal".to_owned()),
            mode: PluginCommandOutputMode::Prompt,
            view: None,
            manifest: None,
            context_tags: Vec::new(),
        },
        effect,
    ))
}

fn cmd_clear(
    session_id: &str,
    store: &GoalStore,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let was_active = store
        .load(session_id)?
        .is_some_and(|state| state.status.is_active());
    let removed = store.delete(session_id)?;
    let message = if removed {
        "Cleared the session goal."
    } else {
        "No goal was configured for this session."
    };
    let effect = if removed && was_active {
        GoalLifecycleEffect::Deactivated {
            session_id: session_id.to_owned(),
        }
    } else {
        GoalLifecycleEffect::None
    };
    Ok((system_output(message), effect))
}

fn cmd_start(
    session_id: &str,
    objective: &str,
    config: &GoalConfig,
    store: &GoalStore,
    overrides: GoalBudgetOverrides,
) -> Result<(PluginCommandOutput, GoalLifecycleEffect)> {
    let state = GoalState::new(objective.to_owned(), config, overrides, now_epoch_ms());
    store.save(session_id, &state)?;

    let effect = GoalLifecycleEffect::Activated {
        session_id: session_id.to_owned(),
        started_at_ms: state.started_at_ms,
        rounds_started: state.rounds_started,
        max_rounds: state.max_rounds,
    };
    let content = match format_budget_summary(&state) {
        Some(budget) => formatdoc! {"
            Work toward the following session goal until it is verified complete ({budget}):

            {objective}"
        },
        None => formatdoc! {"
            Work toward the following session goal until it is verified complete:

            {objective}"
        },
    };
    Ok((
        PluginCommandOutput {
            content,
            description: Some("Start session goal loop".to_owned()),
            mode: PluginCommandOutputMode::Prompt,
            view: None,
            manifest: None,
            context_tags: Vec::new(),
        },
        effect,
    ))
}

/// Formats a human-readable Markdown status report for `state`.
pub fn format_goal_status(state: &GoalState, now_ms: i64) -> String {
    format_goal_status_sections(state, now_ms, true)
}

fn format_goal_status_sections(state: &GoalState, now_ms: i64, include_heading: bool) -> String {
    let elapsed_str = format_duration(state.elapsed_secs(now_ms));
    let elapsed = match state.max_duration_secs {
        Some(cap) => {
            let max_duration = format_duration(cap);
            format!("{elapsed_str} / {max_duration}")
        }
        None => elapsed_str,
    };
    let cost = match state.max_cost_usd {
        Some(cap) => format!("${:.4} / ${cap:.4}", state.cumulative_cost_usd),
        None => format!("${:.4}", state.cumulative_cost_usd),
    };
    let status = state.status;
    let objective = &state.objective;
    let rounds_started = state.rounds_started;
    let rounds = match state.max_rounds {
        Some(cap) => format!("{rounds_started} / {cap}"),
        None => rounds_started.to_string(),
    };

    let mut out = String::new();
    if include_heading {
        out.push_str("## Goal Status\n\n");
    }
    _ = writedoc!(
        out,
        "
        - **Status**: `{status}`
        - **Objective**: {objective}
        - **Rounds**: {rounds}
        - **Elapsed**: {elapsed}
        - **Cost**: {cost}
        "
    );
    if let Some(reason) = &state.last_verdict_reason {
        _ = writeln!(out, "- **Last verdict**: {reason}");
    }
    if !state.progress_notes.is_empty() {
        out.push_str("\n### Progress Notes\n\n");
        for note in &state.progress_notes {
            _ = writeln!(out, "- {note}");
        }
    }
    out.trim_end().to_owned()
}

fn format_budget_summary(state: &GoalState) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(max_rounds) = state.max_rounds {
        parts.push(format!("max {max_rounds} rounds"));
    }
    if let Some(max_duration_secs) = state.max_duration_secs {
        let max_duration = format_duration(max_duration_secs);
        parts.push(format!("max {max_duration}"));
    }
    if let Some(cap) = state.max_cost_usd {
        parts.push(format!("max ${cap:.2}"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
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
        context_tags: Vec::new(),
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
    use indoc::indoc;
    use ox_protocol::plugin::{CommandInvokeParams, PluginCommandContext, PluginCommandOutputMode};
    use tempfile::TempDir;

    use super::{
        GOAL_COMMAND_NAME, GoalCommand, execute_goal_command, format_goal_status,
        parse_goal_command,
    };
    use crate::config::GoalConfig;
    use crate::state::{
        GoalBudgetOverrides, GoalLifecycleEffect, GoalState, GoalStatus, GoalStore,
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
                overrides: GoalBudgetOverrides {
                    max_rounds: Some(15),
                    max_duration_secs: Some(9_000),
                    max_cost_usd: Some(3.25),
                },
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

        let (_, empty_clear_effect) =
            execute_goal_command(&invoke("clear", Some("session-1")), &config, &store)
                .expect("clear when absent");
        assert_eq!(empty_clear_effect, GoalLifecycleEffect::None);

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
            GoalLifecycleEffect::Activated {
                max_rounds: Some(10),
                ..
            }
        ));

        let (status_out, _) =
            execute_goal_command(&invoke("status", Some("session-1")), &config, &store)
                .expect("status");
        assert_eq!(status_out.mode, PluginCommandOutputMode::Markdown);
        assert_eq!(status_out.description.as_deref(), Some("Goal Status"));
        assert!(status_out.content.starts_with("- **Status**: `active`"));
        assert!(status_out.content.contains("Ship feature X"));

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

    #[test]
    fn unlimited_goal_defaults_omit_round_and_duration_caps() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());
        let config = GoalConfig::default();

        let (start_out, start_effect) = execute_goal_command(
            &invoke("Keep refactoring until green", Some("session-open")),
            &config,
            &store,
        )
        .expect("start unlimited");
        assert_eq!(
            start_out.content,
            "Work toward the following session goal until it is verified complete:\n\nKeep refactoring until green"
        );
        assert!(matches!(
            start_effect,
            GoalLifecycleEffect::Activated {
                max_rounds: None,
                ..
            }
        ));

        let (status_out, _) =
            execute_goal_command(&invoke("status", Some("session-open")), &config, &store)
                .expect("status");
        assert!(status_out.content.contains("- **Rounds**: 0\n"));
        assert!(!status_out.content.contains(" / "));

        let (pause_out, _) =
            execute_goal_command(&invoke("pause", Some("session-open")), &config, &store)
                .expect("pause");
        assert!(pause_out.content.contains("Goal paused (round 0)."));
    }

    #[test]
    fn resume_refuses_terminal_goals_and_resets_consecutive_errors_from_paused() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());
        let config = GoalConfig::default();

        for terminal in [
            GoalStatus::Completed,
            GoalStatus::Blocked,
            GoalStatus::Impossible,
        ] {
            let mut state = GoalState::new(
                "Terminal goal".to_owned(),
                &config,
                GoalBudgetOverrides::default(),
                1_000,
            );
            state.status = terminal;
            store.save("session-term", &state).expect("save terminal");

            let (out, effect) =
                execute_goal_command(&invoke("resume", Some("session-term")), &config, &store)
                    .expect("resume terminal");
            assert_eq!(out.mode, PluginCommandOutputMode::System);
            assert!(out.content.contains("cannot be resumed"));
            assert_eq!(effect, GoalLifecycleEffect::None);
            assert_eq!(
                store
                    .load("session-term")
                    .expect("load")
                    .expect("state")
                    .status,
                terminal
            );
        }

        let mut paused = GoalState::new(
            "Paused with errors".to_owned(),
            &config,
            GoalBudgetOverrides::default(),
            1_000,
        );
        paused.status = GoalStatus::Paused;
        paused.consecutive_errors = 4;
        store.save("session-paused", &paused).expect("save paused");

        let (out, effect) =
            execute_goal_command(&invoke("resume", Some("session-paused")), &config, &store)
                .expect("resume paused");
        assert_eq!(out.mode, PluginCommandOutputMode::Prompt);
        assert!(matches!(effect, GoalLifecycleEffect::Activated { .. }));

        let resumed = store.load("session-paused").expect("load").expect("state");
        assert_eq!(resumed.status, GoalStatus::Active);
        assert_eq!(resumed.consecutive_errors, 0);
    }

    #[test]
    fn status_command_uses_clean_title_omits_duplicate_heading_and_freezes_terminal_elapsed() {
        let dir = TempDir::new().expect("tempdir");
        let store = GoalStore::new(dir.path().to_path_buf());
        let config = GoalConfig::default();

        let mut state = GoalState::new(
            "Ship polish".to_owned(),
            &config,
            GoalBudgetOverrides::default(),
            1_000,
        );
        state.mark_terminal(
            GoalStatus::Completed,
            "Verified".to_owned(),
            "[completed] Verified".to_owned(),
            126_000,
        );
        store.save("session-frozen", &state).expect("save terminal");

        let (status_out, _) =
            execute_goal_command(&invoke("status", Some("session-frozen")), &config, &store)
                .expect("status");
        assert_eq!(status_out.description.as_deref(), Some("Goal Status"));
        assert!(status_out.content.starts_with("- **Status**: `completed`"));
        assert!(status_out.content.contains("- **Elapsed**: 2m 5s"));

        let tool_markdown = format_goal_status(&state, 999_999_000);
        assert_eq!(
            tool_markdown,
            indoc! {"
                ## Goal Status

                - **Status**: `completed`
                - **Objective**: Ship polish
                - **Rounds**: 0
                - **Elapsed**: 2m 5s
                - **Cost**: $0.0000
                - **Last verdict**: Verified

                ### Progress Notes

                - [completed] Verified"
            }
        );
    }
}
