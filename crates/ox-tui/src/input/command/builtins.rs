//! Built-in slash command registrations and handlers.

use std::path::PathBuf;

use super::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, CommandSpec, PermissionsCmd,
    SideChatCmd,
};
use crate::app::TranscriptEntry;
use crate::transcript::{
    ExportMetadata, default_export_filename, format_transcript_markdown, last_assistant_message,
    latest_assistant_code_blocks,
};

/// Registers all built-in slash commands and default aliases on `registry`.
pub(super) fn register_builtins(registry: &mut CommandRegistry) {
    registry.register_with_context(
        CommandSpec {
            name: "btw".into(),
            description: "Ask an ephemeral read-only side question without changing history".into(),
            usage: Some("<question>".into()),
            source: CommandSource::BuiltIn,
        },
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
        handle_fork_command,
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
}

fn register_session_builtins(registry: &mut CommandRegistry) {
    registry.register(
        "peers",
        "List active in-process peers and other running ox sessions",
        |_| CommandEffect::ListPeers,
    );
    registry.register_with_context(
        CommandSpec {
            name: "permissions".into(),
            description: "List or clear persisted tool permission allowlist rules".into(),
            usage: Some("[list | clear [session|project|all]]".into()),
            source: CommandSource::BuiltIn,
        },
        handle_permissions_command,
    );
    registry.register_with_context(
        CommandSpec {
            name: "resume".into(),
            description: "Resume another session (or open searchable session picker)".into(),
            usage: Some("[id]".into()),
            source: CommandSource::BuiltIn,
        },
        handle_resume_command,
    );
    registry.register(
        "rewind",
        "Rewind conversation to an earlier user turn",
        handle_rewind_command,
    );
    registry.register_with_context(
        CommandSpec {
            name: "side".into(),
            description: "Open, list, or close the concurrent side-chat pane".into(),
            usage: Some("[topic | list | close]".into()),
            source: CommandSource::BuiltIn,
        },
        handle_side_command,
    );
    registry.register("quit", "Exit the TUI", |_| CommandEffect::Quit);
    registry.register_alias("exit", "quit");
    registry.register_alias("q", "quit");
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

fn handle_permissions_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let mut parts = args.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (None, _, _) | (Some("list"), None, _) => CommandEffect::Permissions(PermissionsCmd::List),
        (Some("clear"), None | Some("all"), None) => {
            CommandEffect::Permissions(PermissionsCmd::ClearAll)
        }
        (Some("clear"), Some("session"), None) => {
            CommandEffect::Permissions(PermissionsCmd::ClearSession)
        }
        (Some("clear"), Some("project"), None) => {
            CommandEffect::Permissions(PermissionsCmd::ClearProject)
        }
        _ => CommandEffect::SystemMessage(
            "usage: /permissions [list | clear [session|project|all]]".into(),
        ),
    }
}
