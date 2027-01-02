//! `/schedule` slash command parsing, execution, and Markdown formatting.

use std::fmt::Write as _;

use anyhow::{Context as _, Result, bail};
use indoc::{formatdoc, indoc};
use jiff::Timestamp;
use ox_protocol::plugin::{
    CommandInvokeParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode,
};

use crate::cron::{CronExpr, resolve_timezone};
use crate::engine::{ScheduleEngine, checked_add_secs_ms};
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
                r#"list | add <in <dur> | every <dur> | cron "<expr>" [tz <iana>] | <iso>> <prompt> | pause <id> | resume <id> | cancel <id>"#.to_owned(),
            ),
            required: false,
        }],
        inline_trigger: None,
    }
}

pub(crate) fn handle_command(
    engine: &ScheduleEngine,
    params: &CommandInvokeParams,
) -> Result<PluginCommandOutput> {
    let (subcommand, rest) = split_first_word(params.args.trim());
    let rest = rest.trim();

    match subcommand {
        "" | "list" => Ok(render_list(&engine.list(true))),

        "help" | "--help" | "-h" => Ok(markdown_output("Schedule usage", usage_help().to_owned())),

        "add" => {
            let (trigger, prompt) = parse_add_args(rest, engine.now_ms())?;
            let schedule = engine.add(
                trigger,
                &prompt,
                params.context.session_id.clone(),
                params.context.cwd.clone(),
            )?;
            let id = &schedule.id;
            let next_str = format_timestamp(schedule.next_fire_at_ms);
            let trig_str = format_trigger(&schedule.trigger);
            let prompt_text = &schedule.prompt;
            let body = formatdoc! {"
                Created schedule `{id}` ({trig_str}).

                - **Next fire**: `{next_str}`
                - **Prompt**: {prompt_text}"
            };
            Ok(markdown_output("Schedule created", body))
        }

        "pause" => {
            if rest.is_empty() {
                bail!("missing schedule ID: usage `/schedule pause <id>`");
            }
            let schedule = engine.pause(rest)?;
            let id = &schedule.id;
            Ok(markdown_output(
                "Schedule paused",
                format!("Paused schedule `{id}`."),
            ))
        }

        "resume" => {
            if rest.is_empty() {
                bail!("missing schedule ID: usage `/schedule resume <id>`");
            }
            let schedule = engine.resume(rest)?;
            let id = &schedule.id;
            let next_str = format_timestamp(schedule.next_fire_at_ms);
            Ok(markdown_output(
                "Schedule resumed",
                format!("Resumed schedule `{id}` (next fire: `{next_str}`)."),
            ))
        }

        "cancel" | "delete" | "rm" => {
            if rest.is_empty() {
                bail!("missing schedule ID: usage `/schedule cancel <id>`");
            }
            let schedule = engine.cancel(rest)?;
            let id = &schedule.id;
            Ok(markdown_output(
                "Schedule cancelled",
                format!("Cancelled schedule `{id}`."),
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
            let fire_at_ms = checked_add_secs_ms(now_ms, secs)?;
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
                .context(r#"usage: `/schedule add cron "<5-field>" [tz <iana>] <prompt>`"#)?;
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
            let usage = usage_line();
            bail!("unrecognized schedule trigger `{candidate}`: {usage}");
        }
    }
}

/// Parses a positive duration such as `30s`, `2h`, or `1h30m` into seconds.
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
        bail!(r#"cron expression must be wrapped in quotes (such as `"0 9 * * 1-5"`)"#);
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
        let help = usage_help();
        return markdown_output(
            "Schedules",
            formatdoc! {"
                No schedules configured.

                {help}"
            },
        );
    }

    let mut out = String::from(indoc! {"
        | ID | Status | Trigger | Next Fire | Fires | Prompt |
        | --- | --- | --- | --- | --- | --- |
    "});
    for schedule in schedules {
        let id = &schedule.id;
        let status = if schedule.enabled { "active" } else { "paused" };
        let trigger = format_trigger(&schedule.trigger);
        let next = format_timestamp(schedule.next_fire_at_ms);
        let fire_count = schedule.fire_count;
        let prompt = schedule.prompt.replace('|', "\\|").replace('\n', " ");
        _ = writeln!(
            out,
            "| `{id}` | {status} | `{trigger}` | `{next}` | {fire_count} | {prompt} |"
        );
    }

    markdown_output("Schedules", out)
}

fn format_trigger(trigger: &Trigger) -> String {
    match trigger {
        Trigger::OneShot { fire_at_ms } => {
            let ts = format_timestamp(Some(*fire_at_ms));
            format!("at {ts}")
        }
        Trigger::Interval { every_secs } => {
            let dur = format_duration(*every_secs);
            format!("every {dur}")
        }
        Trigger::Cron { expr, tz } => {
            let zone = tz.as_deref().unwrap_or("local");
            format!(r#"cron "{expr}" ({zone})"#)
        }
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
    r#"expected `in <dur> <prompt>`, `every <dur> <prompt>`, `cron "<5-field>" [tz <iana>] <prompt>`, or `<iso-timestamp> <prompt>`"#
}

fn usage_help() -> &'static str {
    indoc! {r#"
        Usage:
        - `/schedule list`
        - `/schedule add in 10m Check build status`
        - `/schedule add every 30m Run health check`
        - `/schedule add cron "0 9 * * 1-5" tz UTC Morning review`
        - `/schedule add 2026-12-27T15:00:00Z Deploy release`
        - `/schedule pause <id>`
        - `/schedule resume <id>`
        - `/schedule cancel <id>`"#
    }
}

fn markdown_output(description: &str, content: String) -> PluginCommandOutput {
    PluginCommandOutput {
        content,
        description: Some(description.to_owned()),
        mode: PluginCommandOutputMode::Markdown,
        view: None,
        manifest: None,
        context_tags: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::{parse_add_args, parse_duration_secs, render_list};
    use crate::store::{Schedule, Trigger};

    fn ts_ms(iso: &str) -> i64 {
        iso.parse::<Timestamp>()
            .expect("valid timestamp")
            .as_millisecond()
    }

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

    #[test]
    fn parses_add_trigger_specs_and_rejects_malformed_inputs() {
        let now = ts_ms("2026-06-01T10:00:00Z");

        let valid_cases = [
            (
                "in 10m Check build",
                Trigger::OneShot {
                    fire_at_ms: now + 600_000,
                },
                "Check build",
            ),
            (
                "every 30m Run health check",
                Trigger::Interval { every_secs: 1_800 },
                "Run health check",
            ),
            (
                r#"cron "0 9 * * 1-5" tz UTC Morning review"#,
                Trigger::Cron {
                    expr: "0 9 * * 1-5".into(),
                    tz: Some("UTC".into()),
                },
                "Morning review",
            ),
            (
                "cron '*/15 * * * *' tz America/New_York Check inbox",
                Trigger::Cron {
                    expr: "*/15 * * * *".into(),
                    tz: Some("America/New_York".into()),
                },
                "Check inbox",
            ),
            (
                "at 2026-12-27T15:00:00Z Deploy release",
                Trigger::OneShot {
                    fire_at_ms: ts_ms("2026-12-27T15:00:00Z"),
                },
                "Deploy release",
            ),
            (
                "2026-12-27T15:00:00Z Bare timestamp",
                Trigger::OneShot {
                    fire_at_ms: ts_ms("2026-12-27T15:00:00Z"),
                },
                "Bare timestamp",
            ),
        ];

        for (raw, expected_trigger, expected_prompt) in valid_cases {
            let (trigger, prompt) = parse_add_args(raw, now).expect(raw);
            assert_eq!(trigger, expected_trigger, "case `{raw}`");
            assert_eq!(prompt, expected_prompt, "case `{raw}`");
        }

        for invalid in [
            "",
            "in 10m",
            "every 0s Nope",
            "cron 0 9 * * * Missing quotes",
            r#"cron "0 9 * * *""#,
            r#"cron "0 9 * * *" tz Invalid/Zone Prompt"#,
            "at not-a-timestamp Prompt",
            "2026-12-27T15:00:00Z",
            "unknown 10m Prompt",
        ] {
            _ = parse_add_args(invalid, now).expect_err(&format!("expected error for `{invalid}`"));
        }
    }

    #[test]
    fn render_list_escapes_pipes_and_newlines_in_markdown_table() {
        let empty = render_list(&[]);
        assert!(empty.content.contains("No schedules configured."));

        let rendered = render_list(&[Schedule {
            id: "schedule-1".into(),
            session_id: None,
            cwd: None,
            workspace: None,
            prompt: "Run `a | b`\nsecond line".into(),
            trigger: Trigger::Cron {
                expr: "0 9 * * *".into(),
                tz: None,
            },
            enabled: false,
            next_fire_at_ms: None,
            last_fired_at_ms: None,
            fire_count: 2,
            created_at_ms: 0,
        }]);
        assert!(rendered.content.contains(r"Run `a \| b` second line"));
        assert!(rendered.content.contains("| paused |"));
        assert!(rendered.content.contains(r#"`cron "0 9 * * *" (local)`"#));
    }
}
