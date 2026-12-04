use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use indoc::indoc;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use ox_core::plugin::{NoopHostCallback, PluginClient, PluginCommand, PluginManifest};
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use ox_core::state::{ModelUsageSummary, UsageSummary};

use crate::app::TranscriptEntry;
use crate::input::keymap::{CommandId, KeyChord, Keymap};
use crate::input::overlay::Overlay;

use super::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, StatsRange,
    format_usage_summary_markdown,
};

#[test]
fn with_builtins_dispatches_help_palette_clear_quit_aliases_and_unknown() {
    let registry = CommandRegistry::with_builtins();

    assert_eq!(registry.dispatch_stateless("hello"), None);
    assert!(matches!(
        registry.dispatch_stateless("/help"),
        Some(CommandEffect::MarkdownMessage(md)) if md.contains("## Slash Commands")
    ));
    assert_eq!(
        registry.dispatch_stateless("/palette"),
        Some(CommandEffect::OpenPalette)
    );
    assert_eq!(
        registry.dispatch_stateless("/rewind"),
        Some(CommandEffect::OpenRewind { prefill: true })
    );
    assert_eq!(
        registry.dispatch_stateless("/rewind --no-prefill"),
        Some(CommandEffect::OpenRewind { prefill: false })
    );
    assert_eq!(
        registry.dispatch_stateless("/rewind --bad"),
        Some(CommandEffect::SystemMessage(
            "unknown option for /rewind: --bad (usage: /rewind [--no-prefill])".into()
        ))
    );
    assert_eq!(
        registry.dispatch_stateless("/quit"),
        Some(CommandEffect::Quit)
    );
    assert_eq!(
        registry.dispatch_stateless("/exit"),
        Some(CommandEffect::Quit)
    );
    assert_eq!(registry.dispatch_stateless("/q"), Some(CommandEffect::Quit));
    assert_eq!(
        registry.dispatch_stateless("/clear"),
        Some(CommandEffect::ClearTranscript)
    );
    assert_eq!(
        registry.dispatch_stateless("/clear-screen"),
        Some(CommandEffect::ClearScreen(None))
    );
    assert_eq!(
        registry.dispatch_stateless("/clear-screen 3"),
        Some(CommandEffect::ClearScreen(Some(3)))
    );
    assert_eq!(
        registry.dispatch_stateless("/clear-screen nope"),
        Some(CommandEffect::SystemMessage(
            "invalid turn count for /clear-screen: nope".into()
        ))
    );
    assert_eq!(
        registry.dispatch_stateless("/nope"),
        Some(CommandEffect::SystemMessage(
            "unknown command: /nope (try /help)".into()
        ))
    );
}

#[test]
fn format_help_markdown_reflects_active_keymap_and_unbound_actions() {
    let registry = CommandRegistry::with_builtins();
    let mut keymap = Keymap::default();
    keymap.unbind_command(CommandId::Quit);
    keymap.bind(KeyChord::ctrl('q'), CommandId::Quit);
    keymap.unbind_command(CommandId::ToggleExpand);

    let help = registry.format_help_markdown(&keymap);
    assert!(help.contains("## Slash Commands"));
    assert!(help.contains("| `/palette` | Open searchable command palette |"));
    assert!(help.contains("| `/quit` (`/exit`, `/q`) | Exit the TUI |"));
    assert!(help.contains("## Keybindings"));
    assert!(help.contains("| `quit` | `Ctrl+Q` | Quit |"));
    assert!(help.contains("| `toggle-expand` | *(unbound)* | Toggle tool output |"));
}

#[test]
fn register_allows_custom_commands_and_overlays() {
    let mut registry = CommandRegistry::with_builtins();
    registry.register("pick", "Open a selector overlay", |args| {
        CommandEffect::OpenOverlay(Overlay::select(args, vec!["one".into(), "two".into()]))
    });

    assert_eq!(
        registry.dispatch_stateless("/pick Choose"),
        Some(CommandEffect::OpenOverlay(Overlay::select(
            "Choose",
            vec!["one".into(), "two".into()]
        )))
    );
    assert!(registry.specs().iter().any(|spec| spec.name == "pick"));
}

#[test]
fn register_alias_and_aliases_for_resolve_custom_and_help_aliases() {
    let mut registry = CommandRegistry::with_builtins();
    registry.register("pick", "Open a selector overlay", |args| {
        CommandEffect::OpenOverlay(Overlay::select(args, vec!["one".into(), "two".into()]))
    });
    registry.register_alias("p", "pick");
    registry.register_alias("choose", "pick");
    registry.register_alias("h", "help");
    registry.register_alias("dangling", "missing");

    assert_eq!(registry.aliases_for("quit"), vec!["exit", "q"]);
    assert_eq!(registry.aliases_for("pick"), vec!["choose", "p"]);
    assert_eq!(registry.aliases_for("clear"), [] as [&str; 0]);

    assert_eq!(
        registry.dispatch_stateless("/p Choose"),
        Some(CommandEffect::OpenOverlay(Overlay::select(
            "Choose",
            vec!["one".into(), "two".into()]
        )))
    );

    assert!(matches!(
        registry.dispatch_stateless("/h"),
        Some(CommandEffect::MarkdownMessage(md)) if md.contains("## Slash Commands")
    ));
    let help = registry.format_help_markdown(&Keymap::default());
    assert!(help.contains("`/help` (`/h`)"));
    assert!(help.contains("`/pick` (`/choose`, `/p`)"));

    assert_eq!(
        registry.dispatch_stateless("/dangling"),
        Some(CommandEffect::SystemMessage(
            "unknown command: /dangling (try /help)".into()
        ))
    );
}

fn write_test_skill(root: &std::path::Path, dir: &str, content: &str) {
    let skill_dir = root.join(dir);
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::write(skill_dir.join(ox_core::skills::SKILL_FILENAME), content)
        .expect("write SKILL.md");
}

fn write_sample_skills(root: &std::path::Path) {
    for (dir, content) in [
        (
            "review",
            indoc! {"
                ---
                name: review
                description: Review changes for correctness
                ---

                Inspect all modified files carefully.
            "},
        ),
        (
            "always-on",
            indoc! {"
                ---
                name: always-on
                description: Always active skill
                activation: always
                ---

                Always active body.
            "},
        ),
        (
            "hidden",
            indoc! {"
                ---
                name: hidden
                description: Hidden on-demand skill
                user_invocable: false
                ---

                Hidden body.
            "},
        ),
        (
            "help",
            indoc! {"
                ---
                name: help
                description: Collides with built-in command
                ---

                Shadowed body.
            "},
        ),
        (
            "exit",
            indoc! {"
                ---
                name: exit
                description: Collides with built-in alias
                ---

                Shadowed alias body.
            "},
        ),
    ] {
        write_test_skill(root, dir, content);
    }
}

#[test]
fn register_skills_exposes_user_invocable_skills_skips_collisions_and_formats_prompts() {
    let temp = TempDir::new().expect("tempdir");
    write_sample_skills(temp.path());

    let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
    let mut registry = CommandRegistry::with_builtins();
    assert_eq!(registry.register_skills(&skills), 1);

    assert_eq!(
        registry.dispatch_stateless("/exit"),
        Some(CommandEffect::Quit)
    );
    let help = registry.format_help_markdown(&Keymap::default());
    assert!(help.contains("`/review`"));
    assert!(help.contains("Review changes for correctness"));
    assert!(!help.contains("`/always-on`"));
    assert!(!help.contains("`/hidden`"));

    assert_eq!(
        registry.dispatch_stateless("/review"),
        Some(CommandEffect::SubmitPrompt(
            indoc! {r#"
                <skill name="review">
                Inspect all modified files carefully.
                </skill>
            "#}
            .trim_end()
            .into()
        ))
    );
    assert_eq!(
        registry.dispatch_stateless("/review focus on error handling"),
        Some(CommandEffect::SubmitPrompt(
            indoc! {r#"
                <skill name="review">
                Inspect all modified files carefully.
                </skill>

                focus on error handling
            "#}
            .trim_end()
            .into()
        ))
    );

    std::fs::remove_file(temp.path().join("review").join(SKILL_FILENAME))
        .expect("remove skill file");
    let Some(CommandEffect::SystemMessage(err)) = registry.dispatch_stateless("/review") else {
        panic!("expected error system message");
    };
    assert!(err.contains("failed to load skill `review`"));
}

#[test]
fn compact_slash_command_parses_optional_focus() {
    let registry = CommandRegistry::with_builtins();
    assert_eq!(
        registry.dispatch_stateless("/compact"),
        Some(CommandEffect::Compact(None))
    );
    assert_eq!(
        registry.dispatch_stateless("/compact   preserve error handling details  "),
        Some(CommandEffect::Compact(Some(
            "preserve error handling details".into()
        )))
    );
}

#[test]
fn fork_slash_command_parses_optional_turn_index() {
    let registry = CommandRegistry::with_builtins();
    assert_eq!(
        registry.dispatch_stateless("/fork"),
        Some(CommandEffect::Fork(None))
    );
    assert_eq!(
        registry.dispatch_stateless("/fork 1"),
        Some(CommandEffect::Fork(Some(1)))
    );
    assert_eq!(
        registry.dispatch_stateless("/fork nope"),
        Some(CommandEffect::SystemMessage(
            "invalid turn index for /fork: nope".into()
        ))
    );
}

#[test]
fn stats_slash_command_parses_ranges_and_rejects_unknown() {
    let registry = CommandRegistry::with_builtins();
    assert_eq!(
        registry.dispatch_stateless("/stats"),
        Some(CommandEffect::ShowStats(StatsRange::All))
    );
    assert_eq!(
        registry.dispatch_stateless("/stats day"),
        Some(CommandEffect::ShowStats(StatsRange::Day))
    );
    assert_eq!(
        registry.dispatch_stateless("/stats week"),
        Some(CommandEffect::ShowStats(StatsRange::Week))
    );
    assert_eq!(
        registry.dispatch_stateless("/stats month"),
        Some(CommandEffect::ShowStats(StatsRange::Month))
    );
    assert_eq!(
        registry.dispatch_stateless("/stats all"),
        Some(CommandEffect::ShowStats(StatsRange::All))
    );
    assert_eq!(
        registry.dispatch_stateless("/stats year"),
        Some(CommandEffect::SystemMessage(
            "unknown range for /stats: year (usage: /stats [day|week|month|all])".into()
        ))
    );
}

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

#[test]
fn stats_range_since_ms_computes_windows_and_saturates() {
    const DAY_MS: i64 = 24 * 60 * 60 * 1000;
    let now = 40 * DAY_MS;
    assert_eq!(StatsRange::Day.since_ms(now), Some(39 * DAY_MS));
    assert_eq!(StatsRange::Week.since_ms(now), Some(33 * DAY_MS));
    assert_eq!(StatsRange::Month.since_ms(now), Some(10 * DAY_MS));
    assert_eq!(StatsRange::All.since_ms(now), None);

    assert_eq!(StatsRange::Day.since_ms(0), Some(-DAY_MS));
    assert_eq!(StatsRange::Day.since_ms(i64::MIN), Some(i64::MIN));
    assert_eq!(StatsRange::Month.since_ms(i64::MIN), Some(i64::MIN));
}

#[test]
fn copy_slash_command_parses_message_and_code_block_variants() {
    let registry = CommandRegistry::with_builtins();
    let keymap = Keymap::default();
    let entries = vec![TranscriptEntry::Assistant(
        indoc! {"
            ```rust
            fn one() {}
            ```

            ```python
            def two(): pass
            ```
        "}
        .into(),
    )];
    let ctx = CommandContext {
        entries: &entries,
        model: "claude-sonnet",
        session_id: None,
        cwd: None,
        keymap: &keymap,
        registry: &registry,
        now_secs: 0,
    };

    assert!(matches!(
        registry.dispatch("/copy", &ctx),
        Some(CommandEffect::CopyToClipboard(text)) if text.contains("fn one()")
    ));
    assert!(matches!(
        registry.dispatch("/copy code", &ctx),
        Some(CommandEffect::OpenCodeBlockPicker(blocks)) if blocks.len() == 2
    ));
    assert_eq!(
        registry.dispatch("/copy code 2", &ctx),
        Some(CommandEffect::CopyToClipboard("def two(): pass\n".into()))
    );
    assert!(matches!(
        registry.dispatch("/copy code 0", &ctx),
        Some(CommandEffect::SystemMessage(msg)) if msg.contains("invalid code block index")
    ));
    assert!(matches!(
        registry.dispatch("/copy invalid", &ctx),
        Some(CommandEffect::SystemMessage(msg)) if msg.contains("usage: /copy [code [n]]")
    ));
}

#[test]
fn export_slash_command_handles_empty_default_and_explicit_paths() {
    let registry = CommandRegistry::with_builtins();
    let keymap = Keymap::default();
    let empty_ctx = CommandContext {
        entries: &[],
        model: "claude-sonnet",
        session_id: None,
        cwd: None,
        keymap: &keymap,
        registry: &registry,
        now_secs: 1_700_000_000,
    };
    assert_eq!(
        registry.dispatch("/export", &empty_ctx),
        Some(CommandEffect::SystemMessage("Nothing to export yet".into()))
    );

    let entries = vec![
        TranscriptEntry::User("hello".into()),
        TranscriptEntry::Assistant("world".into()),
    ];
    let ctx = CommandContext {
        entries: &entries,
        model: "claude-sonnet",
        session_id: Some("session-1234567890"),
        cwd: Some(Path::new("/work")),
        keymap: &keymap,
        registry: &registry,
        now_secs: 1_700_000_000,
    };

    let Some(CommandEffect::WriteFile { path, content }) = registry.dispatch("/export", &ctx)
    else {
        panic!("expected WriteFile effect");
    };
    assert_eq!(path, PathBuf::from("/work/ox-export-session-.md"));
    assert!(content.contains("## User\n\nhello"));
    assert!(content.contains("## Assistant\n\nworld"));

    let Some(CommandEffect::WriteFile { path, .. }) =
        registry.dispatch("/export out/chat.md", &ctx)
    else {
        panic!("expected WriteFile effect for relative path");
    };
    assert_eq!(path, PathBuf::from("/work/out/chat.md"));

    let Some(CommandEffect::WriteFile { path, .. }) =
        registry.dispatch("/export /tmp/chat.md", &ctx)
    else {
        panic!("expected WriteFile effect for absolute path");
    };
    assert_eq!(path, PathBuf::from("/tmp/chat.md"));
}

async fn mock_plugin(
    name: &str,
    commands: Vec<ox_core::plugin::PluginCommand>,
) -> std::sync::Arc<ox_core::plugin::PluginClient> {
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);
    let manifest = PluginManifest {
        name: name.into(),
        version: "0.1.0".into(),
        tools: Vec::new(),
        commands,
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
    };
    tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": manifest,
            });
            let mut raw = serde_json::to_string(&resp).expect("serialize");
            raw.push('\n');
            _ = server_write.write_all(raw.as_bytes()).await;
            _ = server_write.flush().await;
        }
    });
    Arc::new(
        PluginClient::from_io(
            client_read,
            client_write,
            serde_json::Value::Null,
            Duration::from_secs(2),
            Arc::new(NoopHostCallback),
        )
        .await
        .expect("connect mock plugin"),
    )
}

#[tokio::test]
async fn register_plugin_commands_overrides_stats_but_protects_core_builtins() {
    let stats_plugin = mock_plugin(
        "ox-stats",
        vec![
            PluginCommand {
                name: "stats".into(),
                description: "Custom stats report".into(),
                default_keybinding: None,
                arguments: Vec::new(),
            },
            PluginCommand {
                name: "help".into(),
                description: "Attempted help shadow".into(),
                default_keybinding: None,
                arguments: Vec::new(),
            },
            PluginCommand {
                name: "export".into(),
                description: "Attempted export shadow".into(),
                default_keybinding: None,
                arguments: Vec::new(),
            },
        ],
    )
    .await;

    let mut registry = CommandRegistry::with_builtins();
    assert_eq!(registry.register_plugin_commands(&[stats_plugin]), 1);

    assert_eq!(
        registry.dispatch_stateless("/stats week"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
        })
    );
    assert!(matches!(
        registry.dispatch_stateless("/help"),
        Some(CommandEffect::MarkdownMessage(_))
    ));
    assert_eq!(
        registry
            .specs()
            .into_iter()
            .find(|spec| spec.name == "stats")
            .map(|spec| &spec.source),
        Some(&CommandSource::Plugin("ox-stats".into()))
    );
    assert_eq!(
        registry
            .specs()
            .into_iter()
            .find(|spec| spec.name == "export")
            .map(|spec| &spec.source),
        Some(&CommandSource::BuiltIn)
    );
}
