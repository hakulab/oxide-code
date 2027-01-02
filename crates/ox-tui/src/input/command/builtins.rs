//! Built-in slash command registrations and handlers.

use std::path::PathBuf;
use std::str::FromStr as _;

use ox_core::client::ReasoningEffort;
use ox_core::commands::{
    BUILTIN_COMPACT, BUILTIN_CONTEXT, BUILTIN_DOCTOR, BUILTIN_EFFORT, BUILTIN_MODE, BUILTIN_MODEL,
    BuiltinCommandMeta, CommandExecution,
};
use ox_core::config::parse_max_parallel_tool_calls;
use ox_core::permissions::SessionMode;

use super::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, CommandSpec, ConcurrencyCmd,
    DiffPaneCmd, HistoryCmd, LayoutCmd, LayoutToggleTarget, LocalEffect, MouseCaptureCmd,
    PluginCmd, SideChatCmd,
};
use crate::app::{DockSlot, PaneKind, TranscriptEntry};
use crate::transcript::{
    ExportMetadata, default_export_filename, format_transcript_markdown, last_assistant_message,
    latest_assistant_code_blocks,
};

pub(super) fn register_builtins(registry: &mut CommandRegistry) {
    register_transcript_builtins(registry);
    register_session_builtins(registry);
    register_ui_builtins(registry);
}

fn register_transcript_builtins(registry: &mut CommandRegistry) {
    registry.register_with_context(
        CommandSpec {
            name: "btw".into(),
            description: "Ask an ephemeral read-only side question without changing history".into(),
            usage: Some("<question>".into()),
            requires_args: true,
            source: CommandSource::BuiltIn,
            execution: CommandExecution::Immediate,
            inline_trigger: None,
        },
        handle_btw_command,
    );
    register_spec(
        registry,
        "clear",
        "Clear the transcript and start a new session",
        None,
        CommandExecution::Queued,
        |_, _| CommandEffect::ClearTranscript,
    );
    register_spec(
        registry,
        "clear-screen",
        "Hide earlier turns while keeping history",
        Some("[turns]"),
        CommandExecution::Immediate,
        handle_clear_screen_command,
    );
    register_builtin_meta(registry, BUILTIN_COMPACT, |args, _| {
        handle_compact_command(args)
    });
    register_builtin_meta(registry, BUILTIN_CONTEXT, |_, _| {
        CommandEffect::Local(LocalEffect::OpenContext)
    });
    register_spec(
        registry,
        "copy",
        "Copy last assistant message or a code block to clipboard",
        Some("[code [n]]"),
        CommandExecution::Immediate,
        handle_copy_command,
    );
    register_spec(
        registry,
        "export",
        "Export conversation transcript to a Markdown file",
        Some("[path]"),
        CommandExecution::Immediate,
        handle_export_command,
    );
    register_spec(
        registry,
        "help",
        "Search slash commands, skills, and keybindings",
        Some("[query]"),
        CommandExecution::Immediate,
        |args, _| {
            CommandEffect::Local(LocalEffect::OpenHelp(
                (!args.is_empty()).then(|| args.to_owned()),
            ))
        },
    );
    register_spec(
        registry,
        "history",
        "Search or clear prompt history",
        Some("[clear [--all]]"),
        CommandExecution::Immediate,
        handle_history_command,
    );
    register_spec(
        registry,
        "recap",
        "Show a read-only recap card of the current session without changing history",
        None,
        CommandExecution::Immediate,
        |_, _| CommandEffect::Recap,
    );
}

fn register_session_builtins(registry: &mut CommandRegistry) {
    register_spec(
        registry,
        "archive",
        "Archive the current session and start a new session",
        None,
        CommandExecution::Queued,
        |_, _| CommandEffect::ArchiveSession,
    );
    register_spec(
        registry,
        "concurrency",
        "Show or set max parallel tool calls",
        Some("[N | unlimited]"),
        CommandExecution::Immediate,
        handle_concurrency_command,
    );
    register_spec(
        registry,
        "detach",
        "Detach from the daemon session without stopping it",
        None,
        CommandExecution::Immediate,
        |_, _| CommandEffect::Detach,
    );
    register_builtin_meta(registry, BUILTIN_EFFORT, handle_effort_command);
    register_spec(
        registry,
        "fork",
        "Fork the active session (optionally up to a 1-based user turn)",
        Some("[turn]"),
        CommandExecution::Queued,
        handle_fork_command,
    );
    register_spec(
        registry,
        "login",
        "Authenticate a configured provider via its auth plugin",
        Some("[provider] [--device] [--no-browser]"),
        CommandExecution::Immediate,
        handle_login_command,
    );
    register_builtin_meta_with_description(
        registry,
        BUILTIN_MODE,
        "Switch session mode or open mode picker with active hooks and guard rules",
        handle_mode_command,
    );
    register_builtin_meta_with_description(
        registry,
        BUILTIN_MODEL,
        "Switch active model (or open model picker)",
        handle_model_command,
    );
    register_spec(
        registry,
        "profile",
        "Switch active profile (or open profile picker)",
        Some("[name | none]"),
        CommandExecution::Immediate,
        handle_profile_command,
    );
    register_spec(
        registry,
        "resume",
        "Resume a session or open the session picker",
        Some("[id]"),
        CommandExecution::Queued,
        handle_resume_command,
    );
    register_spec(
        registry,
        "rewind",
        "Rewind conversation to an earlier user turn",
        Some("[--no-prefill]"),
        CommandExecution::Queued,
        handle_rewind_command,
    );
    register_spec(
        registry,
        "unarchive",
        "Unarchive the current session",
        None,
        CommandExecution::Queued,
        |_, _| CommandEffect::Local(LocalEffect::UnarchiveSession),
    );
}

fn register_ui_builtins(registry: &mut CommandRegistry) {
    register_spec(
        registry,
        "diff",
        "Toggle the right-hand git diff sidebar",
        Some("[close | refresh]"),
        CommandExecution::Immediate,
        handle_diff_command,
    );
    register_builtin_meta(registry, BUILTIN_DOCTOR, handle_doctor_command);
    register_spec(
        registry,
        "layout",
        "Inspect, dock, toggle, resize, or reset TUI layout panes",
        Some(
            "[reset | dock <agents|chat|diff> <left|right|bottom> | toggle <left|right|bottom|agents|chat|diff> | size <left|right|bottom> <percent>]",
        ),
        CommandExecution::Immediate,
        handle_layout_command,
    );
    register_spec(
        registry,
        "mouse",
        "Toggle or set terminal mouse capture for this session",
        Some("[on | off | toggle]"),
        CommandExecution::Immediate,
        handle_mouse_command,
    );
    register_spec(
        registry,
        "palette",
        "Open searchable command palette",
        None,
        CommandExecution::Immediate,
        |_, _| CommandEffect::Local(LocalEffect::OpenPalette),
    );
    register_spec(
        registry,
        "peers",
        "List active in-process peers and other running ox sessions",
        None,
        CommandExecution::Immediate,
        |_, _| CommandEffect::ListPeers,
    );
    register_spec(
        registry,
        "plugin",
        "Show plugin status overlay or reload active plugins",
        Some("[reload]"),
        CommandExecution::Immediate,
        handle_plugin_command,
    );
    register_spec(
        registry,
        "quit",
        "Exit the TUI",
        None,
        CommandExecution::Immediate,
        |_, _| CommandEffect::Quit,
    );
    registry.register_alias("exit", "quit");
    registry.register_alias("q", "quit");
    register_spec(
        registry,
        "side",
        "Open, list, or close the concurrent side-chat pane",
        Some("[topic | list | close]"),
        CommandExecution::Immediate,
        handle_side_command,
    );
    register_spec(
        registry,
        "theme",
        "Preview and switch TUI theme for this session",
        Some("[name]"),
        CommandExecution::Immediate,
        handle_theme_command,
    );
}

fn register_builtin_meta<F>(registry: &mut CommandRegistry, meta: BuiltinCommandMeta, handler: F)
where
    F: Fn(&str, &CommandContext<'_>) -> CommandEffect + Send + Sync + 'static,
{
    registry.register_with_context(meta.to_spec(), handler);
}

fn register_builtin_meta_with_description<F>(
    registry: &mut CommandRegistry,
    meta: BuiltinCommandMeta,
    description: &str,
    handler: F,
) where
    F: Fn(&str, &CommandContext<'_>) -> CommandEffect + Send + Sync + 'static,
{
    let mut spec = meta.to_spec();
    description.clone_into(&mut spec.description);
    registry.register_with_context(spec, handler);
}

fn register_spec<F>(
    registry: &mut CommandRegistry,
    name: &str,
    description: &str,
    usage: Option<&str>,
    execution: CommandExecution,
    handler: F,
) where
    F: Fn(&str, &CommandContext<'_>) -> CommandEffect + Send + Sync + 'static,
{
    registry.register_with_context(
        CommandSpec {
            name: name.into(),
            description: description.into(),
            usage: usage.map(str::to_owned),
            requires_args: false,
            source: CommandSource::BuiltIn,
            execution,
            inline_trigger: None,
        },
        handler,
    );
}

fn handle_btw_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    if args.is_empty() {
        CommandEffect::system_message(format!("Usage: {prefix}btw <question>"))
    } else {
        CommandEffect::AskSideQuestion(args.to_owned())
    }
}

fn handle_clear_screen_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    if args.is_empty() {
        CommandEffect::ClearScreen(None)
    } else if let Ok(keep) = args.parse::<usize>() {
        CommandEffect::ClearScreen(Some(keep))
    } else {
        CommandEffect::system_message(format!(
            "Invalid turn count for {prefix}clear-screen: {args} (usage: {prefix}clear-screen [turns])"
        ))
    }
}

fn handle_compact_command(args: &str) -> CommandEffect {
    let focus = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::Compact(focus)
}

fn handle_concurrency_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandEffect::Concurrency(ConcurrencyCmd::Show);
    }
    match parse_max_parallel_tool_calls(trimmed) {
        Ok(limit) => CommandEffect::Concurrency(ConcurrencyCmd::Set(limit)),
        Err(err) => CommandEffect::system_message(err),
    }
}

fn handle_copy_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    let mut parts = args.split_whitespace();
    match (parts.next(), parts.next(), parts.next()) {
        (None, _, _) => match last_assistant_message(ctx.entries) {
            Some(text) => CommandEffect::CopyToClipboard(text.to_owned()),
            None => CommandEffect::system_message("Nothing to copy yet."),
        },

        (Some("code"), None, _) => resolve_copy_code_block(ctx.entries, None),

        (Some("code"), Some(num), None) => match num.parse::<usize>() {
            Ok(index) if index >= 1 => resolve_copy_code_block(ctx.entries, Some(index)),
            _ => CommandEffect::system_message(format!(
                "Invalid code block index for {prefix}copy code: {num} (expected a positive integer, usage: {prefix}copy [code [n]])"
            )),
        },

        _ => CommandEffect::system_message(format!(
            "Invalid arguments for {prefix}copy: {args} (usage: {prefix}copy [code [n]])"
        )),
    }
}

fn resolve_copy_code_block(entries: &[TranscriptEntry], index: Option<usize>) -> CommandEffect {
    let Some(blocks) = latest_assistant_code_blocks(entries) else {
        return CommandEffect::system_message("No code blocks found.");
    };

    if let Some(one_based) = index {
        return match one_based.checked_sub(1).and_then(|idx| blocks.get(idx)) {
            Some(block) => CommandEffect::CopyToClipboard(block.code.clone()),
            None => CommandEffect::system_message(format!(
                "Code block #{one_based} not found (available: 1..={}).",
                blocks.len()
            )),
        };
    }

    if blocks.len() == 1 {
        return CommandEffect::CopyToClipboard(blocks[0].code.clone());
    }

    CommandEffect::Local(LocalEffect::OpenCodeBlockPicker(blocks))
}

fn handle_diff_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    match args.trim() {
        "" => CommandEffect::DiffPane(DiffPaneCmd::Toggle),
        "close" => CommandEffect::DiffPane(DiffPaneCmd::Close),
        "refresh" => CommandEffect::DiffPane(DiffPaneCmd::Refresh),
        other => CommandEffect::system_message(format!(
            "Invalid arguments for {prefix}diff: {other} (usage: {prefix}diff [close | refresh])"
        )),
    }
}

fn handle_doctor_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    if args.trim().is_empty() {
        CommandEffect::OpenDoctor
    } else {
        let prefix = ctx.command_prefix;
        CommandEffect::system_message(format!("Usage: {prefix}doctor"))
    }
}

fn handle_effort_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    if args.is_empty() {
        return CommandEffect::Effort(None);
    }
    match ReasoningEffort::from_str(args) {
        Ok(level) => CommandEffect::Effort(Some(level)),
        Err(err) => CommandEffect::system_message(err),
    }
}

fn handle_export_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let meta = ExportMetadata {
        model: ctx.model,
        session_id: ctx.session_id,
    };
    let Some(content) = format_transcript_markdown(ctx.entries, &meta) else {
        return CommandEffect::system_message("Nothing to export yet.");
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

fn handle_fork_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    if args.is_empty() {
        CommandEffect::Fork(None)
    } else if let Ok(turn) = args.parse::<usize>()
        && turn >= 1
    {
        CommandEffect::Fork(Some(turn - 1))
    } else {
        CommandEffect::system_message(format!(
            "Invalid turn number for {prefix}fork: {args} (expected a positive integer, usage: {prefix}fork [turn])"
        ))
    }
}

fn handle_history_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    let tokens: Vec<&str> = args.split_whitespace().collect();
    match tokens.as_slice() {
        [] => CommandEffect::Local(LocalEffect::History(HistoryCmd::Search)),
        ["clear"] => CommandEffect::Local(LocalEffect::History(HistoryCmd::ClearProject)),
        ["clear", "--all"] => CommandEffect::Local(LocalEffect::History(HistoryCmd::ClearAll)),
        _ => CommandEffect::system_message(format!("Usage: {prefix}history [clear [--all]]")),
    }
}

fn handle_layout_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    let usage = format!(
        "Usage: {prefix}layout [reset | dock <agents|chat|diff|sessions|plugin> <left|right|bottom> | toggle <left|right|bottom|agents|chat|diff|sessions|plugin> | size <left|right|bottom> <percent>]"
    );
    let tokens: Vec<&str> = args.split_whitespace().collect();
    match tokens.as_slice() {
        [] => CommandEffect::Layout(LayoutCmd::Show),
        ["reset"] => CommandEffect::Layout(LayoutCmd::Reset),
        ["dock", pane_raw, slot_raw] => {
            let Some(pane) = PaneKind::parse(pane_raw) else {
                return CommandEffect::system_message(format!(
                    "Unknown pane `{pane_raw}` (expected agents, chat, diff, sessions, or plugin). {usage}"
                ));
            };
            let Some(slot) = DockSlot::parse(slot_raw) else {
                return CommandEffect::system_message(format!(
                    "Unknown dock slot `{slot_raw}` (expected left, right, or bottom). {usage}"
                ));
            };
            CommandEffect::Layout(LayoutCmd::Dock { pane, slot })
        }
        ["toggle", target_raw] => {
            if let Some(slot) = DockSlot::parse(target_raw) {
                CommandEffect::Layout(LayoutCmd::Toggle(LayoutToggleTarget::Slot(slot)))
            } else if let Some(pane) = PaneKind::parse(target_raw) {
                CommandEffect::Layout(LayoutCmd::Toggle(LayoutToggleTarget::Pane(pane)))
            } else {
                CommandEffect::system_message(format!(
                    "Unknown layout target `{target_raw}`. {usage}"
                ))
            }
        }
        ["size", slot_raw, pct_raw] => {
            let Some(slot) = DockSlot::parse(slot_raw) else {
                return CommandEffect::system_message(format!(
                    "Unknown dock slot `{slot_raw}` (expected left, right, or bottom). {usage}"
                ));
            };
            let cleaned = pct_raw.trim_end_matches('%');
            let Ok(percent) = cleaned.parse::<u8>() else {
                return CommandEffect::system_message(format!(
                    "Invalid percentage `{pct_raw}`. {usage}"
                ));
            };
            if percent == 0 || percent >= 100 {
                return CommandEffect::system_message(format!(
                    "Percentage `{pct_raw}` must be between 1 and 99. {usage}"
                ));
            }
            CommandEffect::Layout(LayoutCmd::Size { slot, percent })
        }
        _ => CommandEffect::system_message(usage),
    }
}

fn handle_login_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    let mut provider: Option<String> = None;
    let mut device = false;
    let mut no_browser = false;

    for token in args.split_whitespace() {
        match token {
            "--device" => device = true,
            "--no-browser" => no_browser = true,
            other if other.starts_with('-') => {
                return CommandEffect::system_message(format!(
                    "Unknown option for {prefix}login: {other} (usage: {prefix}login [provider] [--device] [--no-browser])"
                ));
            }
            name => {
                if provider.is_some() {
                    return CommandEffect::system_message(format!(
                        "Usage: {prefix}login [provider] [--device] [--no-browser]"
                    ));
                }
                provider = Some(name.to_owned());
            }
        }
    }

    CommandEffect::Login {
        provider,
        device,
        no_browser,
    }
}

fn handle_mode_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandEffect::Local(LocalEffect::OpenModePicker);
    }
    match trimmed.parse::<SessionMode>() {
        Ok(mode) => CommandEffect::SetSessionMode(mode),
        Err(err) => CommandEffect::system_message(err),
    }
}

fn handle_model_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let target = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::Model(target)
}

fn handle_mouse_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    let trimmed = args.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "" | "toggle" => CommandEffect::MouseCapture(MouseCaptureCmd::Toggle),
        "on" => CommandEffect::MouseCapture(MouseCaptureCmd::Enable),
        "off" => CommandEffect::MouseCapture(MouseCaptureCmd::Disable),
        _ => CommandEffect::system_message(format!(
            "Invalid arguments for {prefix}mouse: {trimmed} (usage: {prefix}mouse [on | off | toggle])"
        )),
    }
}

fn handle_plugin_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    let mut parts = args.split_whitespace();
    match (parts.next(), parts.next()) {
        (None, _) => CommandEffect::Plugin(PluginCmd::Status),
        (Some("reload"), None) => CommandEffect::Plugin(PluginCmd::Reload),
        _ => CommandEffect::system_message(format!("Usage: {prefix}plugin [reload]")),
    }
}

fn handle_profile_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandEffect::Profile(None);
    }
    if trimmed.split_whitespace().count() > 1 {
        let prefix = ctx.command_prefix;
        return CommandEffect::system_message(format!("Usage: {prefix}profile [name | none]"));
    }
    CommandEffect::Profile(Some(trimmed.to_owned()))
}

fn handle_resume_command(args: &str, _ctx: &CommandContext<'_>) -> CommandEffect {
    let id = (!args.is_empty()).then(|| args.to_owned());
    CommandEffect::OpenResume(id)
}

fn handle_rewind_command(args: &str, ctx: &CommandContext<'_>) -> CommandEffect {
    let prefix = ctx.command_prefix;
    match args {
        "" => CommandEffect::Local(LocalEffect::OpenRewind { prefill: true }),
        "--no-prefill" => CommandEffect::Local(LocalEffect::OpenRewind { prefill: false }),
        other => CommandEffect::system_message(format!(
            "Unknown option for {prefix}rewind: {other} (usage: {prefix}rewind [--no-prefill])"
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
