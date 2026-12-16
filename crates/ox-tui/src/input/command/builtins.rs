//! Built-in slash command registrations and handlers.

use std::path::PathBuf;
use std::str::FromStr as _;

use ox_core::client::ReasoningEffort;
use ox_core::permissions::SessionMode;

use super::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, CommandSpec, DiffPaneCmd,
    PluginCmd, SideChatCmd,
};
use crate::app::TranscriptEntry;
use crate::transcript::{
    ExportMetadata, default_export_filename, format_transcript_markdown, last_assistant_message,
    latest_assistant_code_blocks,
};

pub(super) fn register_builtins(registry: &mut CommandRegistry) {
    register_transcript_builtins(registry);
    register_session_builtins(registry);
}

fn register_transcript_builtins(registry: &mut CommandRegistry) {
    register_spec(
        registry,
        "btw",
        "Ask an ephemeral read-only side question without changing history",
        Some("<question>"),
        handle_btw_command,
    );
    registry.register("clear", "Clear transcript and conversation history", |_| {
        CommandEffect::ClearTranscript
    });
    registry.register(
        "clear-screen",
        "Redraw screen and hide earlier turns (keeps history)",
        handle_clear_screen_command,
    );
    registry.register(
        "compact",
        "Compact conversation history ([focus])",
        handle_compact_command,
    );
    registry.register(
        "context",
        "Show current context window token breakdown",
        |_| CommandEffect::OpenContext,
    );
    register_spec(
        registry,
        "copy",
        "Copy last assistant message or a code block to clipboard",
        Some("[code [n]]"),
        handle_copy_command,
    );
    register_spec(
        registry,
        "export",
        "Export conversation transcript to a Markdown file",
        Some("[path]"),
        handle_export_command,
    );
    register_spec(
        registry,
        "help",
        "Show available slash commands and keybindings",
        None,
        |_, ctx| CommandEffect::MarkdownMessage(ctx.registry.format_help_markdown(ctx.keymap)),
    );
}

fn register_session_builtins(registry: &mut CommandRegistry) {
    register_spec(
        registry,
        "diff",
        "Toggle the right-hand git diff sidebar",
        Some("[close | refresh]"),
        handle_diff_command,
    );
    register_spec(
        registry,
        "doctor",
        "Run offline environment, config, and plugin diagnostics",
        None,
        handle_doctor_command,
    );
    register_spec(
        registry,
        "effort",
        "Select or set reasoning effort level",
        Some("[level]"),
        handle_effort_command,
    );
    registry.register(
        "fork",
        "Fork the active session (optionally up to a user turn index)",
        handle_fork_command,
    );
    register_spec(
        registry,
        "mode",
        "Switch session mode or open mode picker with active hooks and guard rules",
        Some("[auto|plan|manual|yolo]"),
        handle_mode_command,
    );
    register_spec(
        registry,
        "model",
        "Switch active model (or open model picker)",
        Some("[name]"),
        handle_model_command,
    );
    registry.register("palette", "Open searchable command palette", |_| {
        CommandEffect::OpenPalette
    });
    registry.register(
        "peers",
        "List active in-process peers and other running ox sessions",
        |_| CommandEffect::ListPeers,
    );
    register_spec(
        registry,
        "plugin",
        "Show plugin status overlay or reload active plugins",
        Some("[reload]"),
        handle_plugin_command,
    );
    register_spec(
        registry,
        "resume",
        "Resume another session (or open searchable session picker)",
        Some("[id]"),
        handle_resume_command,
    );
    registry.register(
        "rewind",
        "Rewind conversation to an earlier user turn",
        handle_rewind_command,
    );
    register_spec(
        registry,
        "side",
        "Open, list, or close the concurrent side-chat pane",
        Some("[topic | list | close]"),
        handle_side_command,
    );
    register_spec(
        registry,
        "theme",
        "Preview and switch TUI theme for this session",
        Some("[name]"),
        handle_theme_command,
    );
    registry.register("quit", "Exit the TUI", |_| CommandEffect::Quit);
    registry.register_alias("exit", "quit");
    registry.register_alias("q", "quit");
}

fn register_spec<F>(
    registry: &mut CommandRegistry,
    name: &str,
    description: &str,
    usage: Option<&str>,
    handler: F,
) where
    F: Fn(&str, &CommandContext<'_>) -> CommandEffect + Send + Sync + 'static,
{
    registry.register_with_context(
        CommandSpec {
            name: name.into(),
            description: description.into(),
            usage: usage.map(str::to_owned),
            source: CommandSource::BuiltIn,
        },
        handler,
    );
}

fn handle_btw_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    if args.is_empty() {
        CommandEffect::SystemMessage("usage: /btw <question>".into())
    } else {
        CommandEffect::AskSideQuestion(args.to_owned())
    }
}

fn handle_clear_screen_command(args: &str) -> CommandEffect {
    if args.is_empty() {
        CommandEffect::ClearScreen(None)
    } else if let Ok(keep) = args.parse::<usize>() {
        CommandEffect::ClearScreen(Some(keep))
    } else {
        CommandEffect::SystemMessage(format!("invalid turn count for /clear-screen: {args}"))
    }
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

fn handle_diff_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    match args.trim() {
        "" => CommandEffect::DiffPane(DiffPaneCmd::Toggle),
        "close" => CommandEffect::DiffPane(DiffPaneCmd::Close),
        "refresh" => CommandEffect::DiffPane(DiffPaneCmd::Refresh),
        other => CommandEffect::SystemMessage(format!(
            "invalid arguments for /diff: {other} (usage: /diff [close | refresh])"
        )),
    }
}

fn handle_doctor_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    if args.trim().is_empty() {
        CommandEffect::OpenDoctor
    } else {
        CommandEffect::SystemMessage("usage: /doctor".into())
    }
}

fn handle_effort_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    if args.is_empty() {
        return CommandEffect::Effort(None);
    }
    match ReasoningEffort::from_str(args) {
        Ok(level) => CommandEffect::Effort(Some(level)),
        Err(err) => CommandEffect::SystemMessage(err),
    }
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
        match ctx.cwd {
            Some(cwd) => cwd.join(raw_path),
            None => raw_path,
        }
    } else {
        raw_path
    };

    CommandEffect::WriteFile { path, content }
}

fn handle_fork_command(args: &str) -> CommandEffect {
    if args.is_empty() {
        CommandEffect::Fork(None)
    } else if let Ok(turn) = args.parse::<usize>() {
        CommandEffect::Fork(Some(turn))
    } else {
        CommandEffect::SystemMessage(format!("invalid turn index for /fork: {args}"))
    }
}

fn handle_mode_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandEffect::OpenModePicker;
    }
    match trimmed.parse::<SessionMode>() {
        Ok(mode) => CommandEffect::SetSessionMode(mode),
        Err(err) => CommandEffect::SystemMessage(err),
    }
}

fn handle_model_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let target = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::Model(target)
}

fn handle_plugin_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let mut parts = args.split_whitespace();
    match (parts.next(), parts.next()) {
        (None, _) => CommandEffect::Plugin(PluginCmd::Status),
        (Some("reload"), None) => CommandEffect::Plugin(PluginCmd::Reload),
        _ => CommandEffect::SystemMessage("usage: /plugin [reload]".into()),
    }
}

fn handle_resume_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let id = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::OpenResume(id)
}

fn handle_rewind_command(args: &str) -> CommandEffect {
    match args {
        "" => CommandEffect::OpenRewind { prefill: true },
        "--no-prefill" => CommandEffect::OpenRewind { prefill: false },
        other => CommandEffect::SystemMessage(format!(
            "unknown option for /rewind: {other} (usage: /rewind [--no-prefill])"
        )),
    }
}

fn handle_side_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    match args {
        "" => CommandEffect::SideChat(SideChatCmd::Open(None)),
        "list" => CommandEffect::SideChat(SideChatCmd::List),
        "close" => CommandEffect::SideChat(SideChatCmd::Close),
        topic => CommandEffect::SideChat(SideChatCmd::Open(Some(topic.to_owned()))),
    }
}

fn handle_theme_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let target = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::Theme(target)
}
