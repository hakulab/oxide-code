//! `/schedule` slash command parsing, execution, and Markdown formatting.

use std::fmt::Write as _;

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use ox_protocol::plugin::{
    CommandInvokeParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode,
};

use crate::cron::{CronExpr, resolve_timezone};
use crate::engine::ScheduleEngine;
use crate::store::{Schedule, Trigger};

pub(crate) const SCHEDULE_COMMAND_NAME: &str = "schedule";

pub(crate) fn schedule_command() -> PluginCommand {
    PluginCommand {
        name: SCHEDULE_COMMAND_NAME.to_owned(),
        description: "Manage one-shot timers and recurring scheduled prompts".to_owned(),
        default_keybinding: None,
        arguments: vec![PluginCommandArg {
            name: "action".to_owned(),
            description: Some(
                "list | add <in <dur> | every <dur> | cron \"<expr>\" [tz <iana>] | <iso>> <prompt> | pause <id> | resume <id> | cancel <id>".to_owned(),
            ),
            required: false,
        }],
    }
}

pub(crate) fn handle_command(
    engine: &ScheduleEngine,
    params: &CommandInvokeParams,
) -> Result<PluginCommandOutput> {
    let args = params.args.trim();
    if args.is_empty() || args == "list" {
        return Ok(render_list(&engine.list(true)));
    }

    if args == "help" || args == "--help" || args == "-h" {
        return Ok(markdown_output("Schedule usage", usage_help()));
    }

    let (subcommand, rest) = split_first_word(args);
    let rest = rest.trim();

    match subcommand {
        "list" => Ok(render_list(&engine.list(true))),

        "add" => {
            let (trigger, prompt) = parse_add_args(rest, engine.now_ms())?;
            let schedule = engine.add(
                trigger,
                &prompt,
                params.context.session_id.clone(),
                params.context.cwd.clone(),
            )?;
            let next_str = format_timestamp(schedule.next_fire_at_ms);
            let trig_str = format_trigger(&schedule.trigger);
            let body = format!(
                "Created schedule `{}` ({trig_str}).\n\n- **Next fire**: `{next_str}`\n- **Prompt**: {}",
                schedule.id, schedule.prompt
            );
            Ok(markdown_output("Schedule created", body))
        }

        "pause" => {
            if rest.is_empty() {
                bail!("missing schedule ID: usage `/schedule pause <id>`");
            }
            let schedule = engine.pause(rest)?;
            Ok(markdown_output(
                "Schedule paused",
                format!("Paused schedule `{}`.", schedule.id),
            ))
        }

        "resume" => {
            if rest.is_empty() {
                bail!("missing schedule ID: usage `/schedule resume <id>`");
            }
            let schedule = engine.resume(rest)?;
            let next_str = format_timestamp(schedule.next_fire_at_ms);
            Ok(markdown_output(
                "Schedule resumed",
                format!(
                    "Resumed schedule `{}` (next fire: `{next_str}`).",
                    schedule.id
                ),
            ))
        }

        "cancel" | "delete" | "rm" => {
            if rest.is_empty() {
                bail!("missing schedule ID: usage `/schedule cancel <id>`");
            }
            let schedule = engine.cancel(rest)?;
            Ok(markdown_output(
                "Schedule cancelled",
                format!("Cancelled schedule `{}`.", schedule.id),
            ))
        }

        other => bail!(
            "unknown `/schedule` subcommand `{other}` (expected `list`, `add`, `pause`, `resume`, or `cancel`)"
        ),
    }
}

fn parse_add_args(input: &str, now_ms: i64) -> Result<(Trigger, String)> {
    let input = input.trim();
    if input.is_empty() {
        bail!("missing schedule specification: {}", usage_line());
    }

    let (head, rest) = split_first_word(input);
    let rest = rest.trim();

    match head {
        "in" => {
            let (dur_str, prompt) = split_first_word(rest);
            let prompt = prompt.trim();
            if dur_str.is_empty() || prompt.is_empty() {
                bail!(
                    "usage: `/schedule add in <duration> <prompt>` (example: `in 10m Check build`)"
                );
            }
            let secs = parse_duration_secs(dur_str)?;
            let delta_ms = i64::try_from(secs)
                .ok()
                .and_then(|s| s.checked_mul(1_000))
                .context("duration overflow")?;
            let fire_at_ms = now_ms
                .checked_add(delta_ms)
                .context("fire timestamp overflow")?;
            Ok((Trigger::OneShot { fire_at_ms }, prompt.to_owned()))
        }

        "every" => {
            let (dur_str, prompt) = split_first_word(rest);
            let prompt = prompt.trim();
            if dur_str.is_empty() || prompt.is_empty() {
                bail!(
                    "usage: `/schedule add every <duration> <prompt>` (example: `every 30m Check CI`)"
                );
            }
            let every_secs = parse_duration_secs(dur_str)?;
            Ok((Trigger::Interval { every_secs }, prompt.to_owned()))
        }

        "cron" => {
            let (expr_str, after_expr) = parse_quoted_string(rest)
                .context("usage: `/schedule add cron \"<5-field>\" [tz <iana>] <prompt>`")?;
            let parsed = CronExpr::parse(&expr_str)?;
            let after_expr = after_expr.trim();

            let (tz_opt, prompt) = if let Some(tz_rest) = after_expr.strip_prefix("tz ") {
                let (tz_name, prompt) = split_first_word(tz_rest.trim());
                (Some(tz_name), prompt.trim())
            } else {
                (None, after_expr)
            };

            if prompt.is_empty() {
                bail!("missing prompt after cron expression");
            }
            let (_, tz_name) = resolve_timezone(tz_opt)?;
            Ok((
                Trigger::Cron {
                    expr: parsed.as_str().to_owned(),
                    tz: tz_name,
                },
                prompt.to_owned(),
            ))
        }

        "at" => {
            let (ts_str, prompt) = split_first_word(rest);
            let prompt = prompt.trim();
            if ts_str.is_empty() || prompt.is_empty() {
                bail!("usage: `/schedule add at <iso-timestamp> <prompt>`");
            }
            let ts: Timestamp = ts_str
                .parse()
                .with_context(|| format!("invalid ISO-8601 timestamp `{ts_str}`"))?;
            Ok((
                Trigger::OneShot {
                    fire_at_ms: ts.as_millisecond(),
                },
                prompt.to_owned(),
            ))
        }

        candidate => {
            if let Ok(ts) = candidate.parse::<Timestamp>() {
                if rest.is_empty() {
                    bail!("missing prompt after timestamp `{candidate}`");
                }
                return Ok((
                    Trigger::OneShot {
                        fire_at_ms: ts.as_millisecond(),
                    },
                    rest.to_owned(),
                ));
            }
            bail!(
                "unrecognized schedule trigger `{candidate}`: {}",
                usage_line()
            );
        }
    }
}

/// Parses a human duration such as `30s`, `10m`, `2h`, `1d`, or compound `1h30m` into positive
/// seconds.
pub(crate) fn parse_duration_secs(input: &str) -> Result<u64> {
    let raw = input.trim();
    if raw.is_empty() {
        bail!("empty duration");
    }

    let mut total: u64 = 0;
    let mut num_buf = String::new();
    let mut parsed_any = false;

    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            num_buf.push(ch);
        } else {
            if num_buf.is_empty() {
                bail!("invalid duration `{raw}`: expected digits before unit `{ch}`");
            }
            let value: u64 = num_buf
                .parse()
                .with_context(|| format!("invalid number in duration `{raw}`"))?;
            num_buf.clear();
            let multiplier: u64 = match ch {
                's' | 'S' => 1,
                'm' | 'M' => 60,
                'h' | 'H' => 3_600,
                'd' | 'D' => 86_400,
                other => {
                    bail!("unknown duration unit `{other}` in `{raw}` (expected s, m, h, or d)")
                }
            };
            let part = value.checked_mul(multiplier).context("duration overflow")?;
            total = total.checked_add(part).context("duration overflow")?;
            parsed_any = true;
        }
    }

    if !num_buf.is_empty() {
        bail!("missing unit in duration `{raw}` (append s, m, h, or d)");
    }
    if !parsed_any || total == 0 {
        bail!("duration `{raw}` must be at least 1s");
    }

    Ok(total)
}

fn parse_quoted_string(input: &str) -> Result<(String, &str)> {
    let input = input.trim_start();
    let mut chars = input.char_indices();
    let Some((_, quote)) = chars.next() else {
        bail!("expected quoted cron expression");
    };
    if quote != '"' && quote != '\'' {
        bail!("cron expression must be wrapped in quotes (such as `\"0 9 * * 1-5\"`)");
    }

    for (idx, ch) in chars {
        if ch == quote {
            let content = input[quote.len_utf8()..idx].to_owned();
            let rest = &input[(idx + ch.len_utf8())..];
            return Ok((content, rest));
        }
    }

    bail!("unterminated quoted cron expression");
}

fn split_first_word(input: &str) -> (&str, &str) {
    match input.find(char::is_whitespace) {
        Some(idx) => (&input[..idx], &input[idx..]),
        None => (input, ""),
    }
}

fn render_list(schedules: &[Schedule]) -> PluginCommandOutput {
    if schedules.is_empty() {
        return markdown_output(
            "Schedules",
            format!("No schedules configured.\n\n{}", usage_help()),
        );
    }

    let mut out = String::from(
        "| ID | Status | Trigger | Next Fire | Fires | Prompt |\n| --- | --- | --- | --- | --- | --- |\n",
    );
    for schedule in schedules {
        let status = if schedule.enabled { "active" } else { "paused" };
        let trigger = format_trigger(&schedule.trigger);
        let next = format_timestamp(schedule.next_fire_at_ms);
        let prompt = schedule.prompt.replace('|', "\\|").replace('\n', " ");
        _ = writeln!(
            out,
            "| `{}` | {status} | `{trigger}` | `{next}` | {} | {prompt} |",
            schedule.id, schedule.fire_count
        );
    }

    markdown_output("Schedules", out)
}

fn format_trigger(trigger: &Trigger) -> String {
    match trigger {
        Trigger::OneShot { fire_at_ms } => format!("at {}", format_timestamp(Some(*fire_at_ms))),
        Trigger::Interval { every_secs } => format!("every {}", format_duration(*every_secs)),
        Trigger::Cron { expr, tz } => format!("cron \"{expr}\" ({tz})"),
    }
}

fn format_duration(secs: u64) -> String {
    if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn format_timestamp(ts_ms: Option<i64>) -> String {
    let Some(ms) = ts_ms else {
        return "-".to_owned();
    };
    Timestamp::from_millisecond(ms).map_or_else(|_| ms.to_string(), |ts| ts.to_string())
}

fn usage_line() -> &'static str {
    "expected `in <dur> <prompt>`, `every <dur> <prompt>`, `cron \"<5-field>\" [tz <iana>] <prompt>`, or `<iso-timestamp> <prompt>`"
}

fn usage_help() -> String {
    [
        "Usage:",
        "- `/schedule list`",
        "- `/schedule add in 10m Check build status`",
        "- `/schedule add every 30m Run health check`",
        "- `/schedule add cron \"0 9 * * 1-5\" tz UTC Morning review`",
        "- `/schedule add 2026-12-27T15:00:00Z Deploy release`",
        "- `/schedule pause <id>`",
        "- `/schedule resume <id>`",
        "- `/schedule cancel <id>`",
    ]
    .join("\n")
}

fn markdown_output(description: &str, content: String) -> PluginCommandOutput {
    PluginCommandOutput {
        content,
        description: Some(description.to_owned()),
        mode: PluginCommandOutputMode::Markdown,
        view: None,
        manifest: None,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_duration_secs;

    #[test]
    fn parses_simple_and_compound_durations() {
        assert_eq!(parse_duration_secs("30s").expect("30s"), 30);
        assert_eq!(parse_duration_secs("10m").expect("10m"), 600);
        assert_eq!(parse_duration_secs("2h").expect("2h"), 7_200);
        assert_eq!(parse_duration_secs("1d").expect("1d"), 86_400);
        assert_eq!(parse_duration_secs("1h30m15s").expect("compound"), 5_415);

        for bad in ["", "0s", "10", "5w", "m10"] {
            _ = parse_duration_secs(bad).expect_err(&format!("expected error for `{bad}`"));
        }
    }
}
