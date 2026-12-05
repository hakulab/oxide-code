//! Built-in slash command registrations, handlers, and Markdown formatters.

use std::path::PathBuf;

use ox_core::state::UsageSummary;

use super::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, CommandSpec, StatsRange,
};
use crate::app::TranscriptEntry;
use crate::transcript::{
    ExportMetadata, default_export_filename, format_transcript_markdown, last_assistant_message,
    latest_assistant_code_blocks,
};

/// Registers all built-in slash commands and default aliases on `registry`.
pub(super) fn register_builtins(registry: &mut CommandRegistry) {
    registry.register("clear", "Clear transcript and conversation history", |_| {
        CommandEffect::ClearTranscript
    });
    registry.register(
        "clear-screen",
        "Redraw screen and hide earlier turns (keeps history)",
        |args| {
            if args.is_empty() {
                CommandEffect::ClearScreen(None)
            } else if let Ok(keep) = args.parse::<usize>() {
                CommandEffect::ClearScreen(Some(keep))
            } else {
                CommandEffect::SystemMessage(format!(
                    "invalid turn count for /clear-screen: {args}"
                ))
            }
        },
    );
    registry.register(
        "compact",
        "Compact conversation history ([focus])",
        handle_compact_command,
    );
    registry.register_with_context(
        CommandSpec {
            name: "copy".into(),
            description: "Copy last assistant message or a code block to clipboard".into(),
            usage: Some("[code [n]]".into()),
            source: CommandSource::BuiltIn,
        },
        handle_copy_command,
    );
    registry.register_with_context(
        CommandSpec {
            name: "export".into(),
            description: "Export conversation transcript to a Markdown file".into(),
            usage: Some("[path]".into()),
            source: CommandSource::BuiltIn,
        },
        handle_export_command,
    );
    registry.register(
        "fork",
        "Fork the active session (optionally up to a user turn index)",
        |args| {
            if args.is_empty() {
                CommandEffect::Fork(None)
            } else if let Ok(turn) = args.parse::<usize>() {
                CommandEffect::Fork(Some(turn))
            } else {
                CommandEffect::SystemMessage(format!("invalid turn index for /fork: {args}"))
            }
        },
    );
    registry.register_with_context(
        CommandSpec {
            name: "help".into(),
            description: "Show available slash commands and keybindings".into(),
            usage: None,
            source: CommandSource::BuiltIn,
        },
        |_, ctx| CommandEffect::MarkdownMessage(ctx.registry.format_help_markdown(ctx.keymap)),
    );
    registry.register("palette", "Open searchable command palette", |_| {
        CommandEffect::OpenPalette
    });
    register_session_builtins(registry);
    registry.register_with_context(
        CommandSpec {
            name: "stats".into(),
            description: "Show token usage statistics ([day|week|month|all])".into(),
            usage: Some("[day|week|month|all]".into()),
            source: CommandSource::BuiltIn,
        },
        |args, _| match args {
            "" | "all" => CommandEffect::ShowStats(StatsRange::All),
            "day" => CommandEffect::ShowStats(StatsRange::Day),
            "week" => CommandEffect::ShowStats(StatsRange::Week),
            "month" => CommandEffect::ShowStats(StatsRange::Month),
            other => CommandEffect::SystemMessage(format!(
                "unknown range for /stats: {other} (usage: /stats [day|week|month|all])"
            )),
        },
    );
    registry.register("quit", "Exit the TUI", |_| CommandEffect::Quit);
    registry.register_alias("exit", "quit");
    registry.register_alias("q", "quit");
}

fn register_session_builtins(registry: &mut CommandRegistry) {
    registry.register_with_context(
        CommandSpec {
            name: "resume".into(),
            description: "Resume another session (or open searchable session picker)".into(),
            usage: Some("[id]".into()),
            source: CommandSource::BuiltIn,
        },
        |args, _| {
            let id = (!args.is_empty()).then(|| args.to_owned());
            CommandEffect::OpenResume(id)
        },
    );
    registry.register(
        "rewind",
        "Rewind conversation to an earlier user turn",
        |args| match args {
            "" => CommandEffect::OpenRewind { prefill: true },
            "--no-prefill" => CommandEffect::OpenRewind { prefill: false },
            other => CommandEffect::SystemMessage(format!(
                "unknown option for /rewind: {other} (usage: /rewind [--no-prefill])"
            )),
        },
    );
}

/// Formats a [`UsageSummary`] for `range` as a Markdown report with totals and per-model breakdown.
#[must_use]
pub fn format_usage_summary_markdown(range: StatsRange, summary: &UsageSummary) -> String {
    let heading = format!("## Usage Statistics ({})", range.label());
    if summary.turns == 0 {
        return format!("{heading}\n\nNo usage recorded for this period.");
    }

    let mut lines = vec![
        heading,
        String::new(),
        "| Metric | Value |".to_owned(),
        "| --- | --- |".to_owned(),
        format!("| Turns | {} |", format_count(summary.turns)),
        format!("| Input tokens | {} |", format_count(summary.input_tokens)),
        format!(
            "| Output tokens | {} |",
            format_count(summary.output_tokens)
        ),
        format!(
            "| Cache read | {} |",
            format_count(summary.cache_read_tokens)
        ),
        format!(
            "| Cache write | {} |",
            format_count(summary.cache_write_tokens)
        ),
        String::new(),
        "### By Model".to_owned(),
        String::new(),
        "| Model | Turns | Input | Output | Cache Read | Cache Write |".to_owned(),
        "| --- | --- | --- | --- | --- | --- |".to_owned(),
    ];

    for model in &summary.by_model {
        lines.push(format!(
            "| `{}` | {} | {} | {} | {} | {} |",
            model.model,
            format_count(model.turns),
            format_count(model.input_tokens),
            format_count(model.output_tokens),
            format_count(model.cache_read_tokens),
            format_count(model.cache_write_tokens),
        ));
    }

    lines.join("\n")
}

/// Formats a `<skill name="...">` XML block with trimmed body content.
#[must_use]
pub(crate) fn format_skill_block(name: &str, body: &str) -> String {
    ox_core::skills::format_skill_block(name, body.trim())
}

pub(super) fn format_skill_prompt(name: &str, body: &str, args: &str) -> String {
    let block = format_skill_block(name, body);
    if args.is_empty() {
        block
    } else {
        format!("{block}\n\n{args}")
    }
}

fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn handle_compact_command(args: &str) -> CommandEffect {
    let focus = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::Compact(focus)
}

fn handle_copy_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let mut parts = args.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (None, _, _) => match last_assistant_message(ctx.entries) {
            Some(text) => CommandEffect::CopyToClipboard(text.to_owned()),
            None => CommandEffect::SystemMessage("Nothing to copy yet".into()),
        },

        (Some("code"), None, _) => resolve_copy_code_block(ctx.entries, None),

        (Some("code"), Some(num), None) => match num.parse::<usize>() {
            Ok(index) if index >= 1 => resolve_copy_code_block(ctx.entries, Some(index)),
            _ => CommandEffect::SystemMessage(format!(
                "invalid code block index for /copy code: {num} (expected a positive integer)"
            )),
        },

        _ => CommandEffect::SystemMessage(format!(
            "invalid arguments for /copy: {args} (usage: /copy [code [n]])"
        )),
    }
}

fn resolve_copy_code_block(entries: &[TranscriptEntry], index: Option<usize>) -> CommandEffect {
    let Some(blocks) = latest_assistant_code_blocks(entries) else {
        return CommandEffect::SystemMessage("No code blocks found".into());
    };

    if let Some(one_based) = index {
        return match one_based.checked_sub(1).and_then(|idx| blocks.get(idx)) {
            Some(block) => CommandEffect::CopyToClipboard(block.code.clone()),
            None => CommandEffect::SystemMessage(format!(
                "Code block #{one_based} not found (available: 1..={})",
                blocks.len()
            )),
        };
    }

    if blocks.len() == 1 {
        return CommandEffect::CopyToClipboard(blocks[0].code.clone());
    }

    CommandEffect::OpenCodeBlockPicker(blocks)
}

fn handle_export_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let meta = ExportMetadata {
        model: ctx.model,
        session_id: ctx.session_id,
    };
    let Some(content) = format_transcript_markdown(ctx.entries, &meta) else {
        return CommandEffect::SystemMessage("Nothing to export yet".into());
    };

    let raw_path = if args.is_empty() {
        PathBuf::from(default_export_filename(ctx.session_id, ctx.now_secs))
    } else {
        PathBuf::from(args)
    };
    let path = if raw_path.is_relative() {
        ctx.cwd.map_or(raw_path.clone(), |cwd| cwd.join(&raw_path))
    } else {
        raw_path
    };

    CommandEffect::WriteFile { path, content }
}

#[cfg(test)]
mod tests {
    use ox_core::state::{ModelUsageSummary, UsageSummary};

    use super::{StatsRange, format_usage_summary_markdown};

    #[test]
    fn format_usage_summary_markdown_renders_empty_and_populated_tables() {
        let empty = format_usage_summary_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(empty.contains("## Usage Statistics (Last 24 hours)"));
        assert!(empty.contains("No usage recorded for this period."));

        let summary = UsageSummary {
            turns: 3,
            input_tokens: 1_250,
            output_tokens: 450,
            cache_read_tokens: 100,
            cache_write_tokens: 50,
            cost_micros: 0,
            by_model: vec![ModelUsageSummary {
                model: "gemini-4-hydrogen".into(),
                turns: 3,
                input_tokens: 1_250,
                output_tokens: 450,
                cache_read_tokens: 100,
                cache_write_tokens: 50,
                cost_micros: 0,
            }],
        };

        let rendered = format_usage_summary_markdown(StatsRange::All, &summary);
        assert!(rendered.contains("## Usage Statistics (All time)"));
        assert!(rendered.contains("| Turns | 3 |"));
        assert!(rendered.contains("| Input tokens | 1,250 |"));
        assert!(rendered.contains("| Output tokens | 450 |"));
        assert!(rendered.contains("| `gemini-4-hydrogen` | 3 | 1,250 | 450 | 100 | 50 |"));
    }
}
