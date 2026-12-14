use std::path::{Path, PathBuf};
use std::sync::Arc;

use indoc::indoc;
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use ox_core::test_support::TEST_MODEL;
use tempfile::TempDir;

use super::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, PluginCmd, SideChatCmd,
};
use crate::app::TranscriptEntry;
use crate::input::keymap::{CommandId, KeyChord, Keymap};
use crate::input::overlay::Overlay;
use crate::test_support::{mock_plugin, plugin_cmd};

#[test]
fn with_builtins_dispatches_stateless_commands_aliases_and_errors() {
    let registry = CommandRegistry::with_builtins();

    assert!(matches!(
        registry.dispatch_stateless("/help"),
        Some(CommandEffect::MarkdownMessage(md)) if md.contains("## Slash Commands")
    ));

    let cases = [
        ("hello", None),
        (
            "/btw",
            Some(CommandEffect::SystemMessage(
                "usage: /btw <question>".into(),
            )),
        ),
        (
            "/btw   why does this borrow fail?  ",
            Some(CommandEffect::AskSideQuestion(
                "why does this borrow fail?".into(),
            )),
        ),
        ("/palette", Some(CommandEffect::OpenPalette)),
        ("/rewind", Some(CommandEffect::OpenRewind { prefill: true })),
        (
            "/rewind --no-prefill",
            Some(CommandEffect::OpenRewind { prefill: false }),
        ),
        (
            "/rewind --bad",
            Some(CommandEffect::SystemMessage(
                "unknown option for /rewind: --bad (usage: /rewind [--no-prefill])".into(),
            )),
        ),
        ("/quit", Some(CommandEffect::Quit)),
        ("/exit", Some(CommandEffect::Quit)),
        ("/q", Some(CommandEffect::Quit)),
        ("/clear", Some(CommandEffect::ClearTranscript)),
        ("/clear-screen", Some(CommandEffect::ClearScreen(None))),
        ("/clear-screen 3", Some(CommandEffect::ClearScreen(Some(3)))),
        (
            "/clear-screen nope",
            Some(CommandEffect::SystemMessage(
                "invalid turn count for /clear-screen: nope".into(),
            )),
        ),
        ("/compact", Some(CommandEffect::Compact(None))),
        (
            "/compact   preserve error handling details  ",
            Some(CommandEffect::Compact(Some(
                "preserve error handling details".into(),
            ))),
        ),
        ("/context", Some(CommandEffect::OpenContext)),
        ("/fork", Some(CommandEffect::Fork(None))),
        ("/fork 1", Some(CommandEffect::Fork(Some(1)))),
        (
            "/fork nope",
            Some(CommandEffect::SystemMessage(
                "invalid turn index for /fork: nope".into(),
            )),
        ),
        (
            "/side",
            Some(CommandEffect::SideChat(SideChatCmd::Open(None))),
        ),
        (
            "/side   explore cache layout ",
            Some(CommandEffect::SideChat(SideChatCmd::Open(Some(
                "explore cache layout".into(),
            )))),
        ),
        (
            "/side close",
            Some(CommandEffect::SideChat(SideChatCmd::Close)),
        ),
        (
            "/side list",
            Some(CommandEffect::SideChat(SideChatCmd::List)),
        ),
        (
            "/nope",
            Some(CommandEffect::SystemMessage(
                "unknown command: /nope (try /help)".into(),
            )),
        ),
    ];

    for (input, expected) in cases {
        assert_eq!(
            registry.dispatch_stateless(input),
            expected,
            "input: {input}"
        );
    }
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
    assert!(
        help.contains(
            "| `toggle-expand` | *(unbound)* | Toggle expanded thinking and tool output |"
        )
    );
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

fn write_test_skill(root: &Path, dir: &str, content: &str) {
    let skill_dir = root.join(dir);
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::write(skill_dir.join(SKILL_FILENAME), content).expect("write SKILL.md");
}

fn write_sample_skills(root: &Path) {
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
                user-invocable: false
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
                </skill>"#
            }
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

                focus on error handling"#
            }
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
        model: TEST_MODEL,
        session_id: None,
        cwd: None,
        keymap: &keymap,
        registry: &registry,
        now_secs: 0,
    };

    assert!(matches!(
        registry.dispatch("/copy", '/', &ctx),
        Some(CommandEffect::CopyToClipboard(text)) if text.contains("fn one()")
    ));
    assert!(matches!(
        registry.dispatch("/copy code", '/', &ctx),
        Some(CommandEffect::OpenCodeBlockPicker(blocks)) if blocks.len() == 2
    ));
    assert_eq!(
        registry.dispatch("/copy code 2", '/', &ctx),
        Some(CommandEffect::CopyToClipboard("def two(): pass\n".into()))
    );
    assert!(matches!(
        registry.dispatch("/copy code 0", '/', &ctx),
        Some(CommandEffect::SystemMessage(msg)) if msg.contains("invalid code block index")
    ));
    assert!(matches!(
        registry.dispatch("/copy invalid", '/', &ctx),
        Some(CommandEffect::SystemMessage(msg)) if msg.contains("usage: /copy [code [n]]")
    ));
}

#[test]
fn export_slash_command_handles_empty_default_and_explicit_paths() {
    let registry = CommandRegistry::with_builtins();
    let keymap = Keymap::default();
    let empty_ctx = CommandContext {
        entries: &[],
        model: TEST_MODEL,
        session_id: None,
        cwd: None,
        keymap: &keymap,
        registry: &registry,
        now_secs: 1_700_000_000,
    };
    assert_eq!(
        registry.dispatch("/export", '/', &empty_ctx),
        Some(CommandEffect::SystemMessage("Nothing to export yet".into()))
    );

    let entries = vec![
        TranscriptEntry::User("hello".into()),
        TranscriptEntry::Assistant("world".into()),
    ];
    let ctx = CommandContext {
        entries: &entries,
        model: TEST_MODEL,
        session_id: Some("session-1234567890"),
        cwd: Some(Path::new("/work")),
        keymap: &keymap,
        registry: &registry,
        now_secs: 1_700_000_000,
    };

    let Some(CommandEffect::WriteFile { path, content }) = registry.dispatch("/export", '/', &ctx)
    else {
        panic!("expected WriteFile effect");
    };
    assert_eq!(path, PathBuf::from("/work/ox-export-session-.md"));
    assert!(content.contains("## User\n\nhello"));
    assert!(content.contains("## Assistant\n\nworld"));

    let Some(CommandEffect::WriteFile { path, .. }) =
        registry.dispatch("/export out/chat.md", '/', &ctx)
    else {
        panic!("expected WriteFile effect for relative path");
    };
    assert_eq!(path, PathBuf::from("/work/out/chat.md"));

    let Some(CommandEffect::WriteFile { path, .. }) =
        registry.dispatch("/export /tmp/chat.md", '/', &ctx)
    else {
        panic!("expected WriteFile effect for absolute path");
    };
    assert_eq!(path, PathBuf::from("/tmp/chat.md"));
}

#[tokio::test]
async fn register_plugin_commands_namespaces_commands_and_protects_builtins() {
    let stats_plugin = mock_plugin(
        "ox-stats",
        vec![
            plugin_cmd("stats", "Custom stats report"),
            plugin_cmd("help", "Attempted help shadow"),
            plugin_cmd("export", "Attempted export shadow"),
            plugin_cmd("context", "Attempted context shadow"),
            plugin_cmd("exit", "Attempted exit alias shadow"),
        ],
    )
    .await;

    let mut registry = CommandRegistry::with_builtins();
    let result = registry.register_plugin_commands(&[stats_plugin]);

    assert_eq!(result.registered, 5);
    assert_eq!(
        result.warnings,
        vec![
            "Plugin `ox-stats` command `/context` collides with built-in command `/context`; use `/ox-stats:context` instead.",
            "Plugin `ox-stats` command `/exit` collides with built-in alias `/exit`; use `/ox-stats:exit` instead.",
            "Plugin `ox-stats` command `/export` collides with built-in command `/export`; use `/ox-stats:export` instead.",
            "Plugin `ox-stats` command `/help` collides with built-in command `/help`; use `/ox-stats:help` instead.",
        ]
    );

    let expected_stats = Some(CommandEffect::InvokePluginCommand {
        plugin: "ox-stats".into(),
        command: "stats".into(),
        args: "week".into(),
    });
    assert_eq!(
        registry.dispatch_stateless("/ox-stats:stats week"),
        expected_stats
    );
    assert_eq!(registry.dispatch_stateless("/stats week"), expected_stats);
    assert_eq!(
        registry.dispatch_stateless("/ox-stats:help"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "help".into(),
            args: String::new(),
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/ox-stats:exit"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "exit".into(),
            args: String::new(),
        })
    );

    assert!(matches!(
        registry.dispatch_stateless("/help"),
        Some(CommandEffect::MarkdownMessage(_))
    ));
    assert_eq!(
        registry.dispatch_stateless("/context"),
        Some(CommandEffect::OpenContext)
    );
    assert_eq!(
        registry.dispatch_stateless("/exit"),
        Some(CommandEffect::Quit)
    );

    assert_eq!(
        registry
            .specs()
            .into_iter()
            .find(|spec| spec.name == "ox-stats:stats")
            .map(|spec| &spec.source),
        Some(&CommandSource::Plugin("ox-stats".into()))
    );
    assert_eq!(
        registry
            .plugin_aliases()
            .into_iter()
            .map(|(alias, spec)| (alias, spec.name.as_str()))
            .collect::<Vec<_>>(),
        vec![("stats", "ox-stats:stats")]
    );

    let help = registry.format_help_markdown(&Keymap::default());
    assert!(help.contains("| `/ox-stats:stats` (`/stats`) | Custom stats report |"));
    assert!(help.contains("| `/ox-stats:help` | Attempted help shadow |"));
}

#[tokio::test]
async fn register_plugin_commands_disables_bare_alias_on_cross_plugin_collision() {
    let alpha = mock_plugin(
        "alpha",
        vec![
            plugin_cmd("deploy", "Alpha deploy"),
            plugin_cmd("status", "Alpha status"),
        ],
    )
    .await;
    let beta = mock_plugin("beta", vec![plugin_cmd("deploy", "Beta deploy")]).await;

    let mut registry = CommandRegistry::with_builtins();
    let first = registry.register_plugin_commands(&[alpha, beta]);

    assert_eq!(first.registered, 3);
    assert_eq!(
        first.warnings,
        vec![
            "Plugin command collision on `/deploy` between `alpha`, `beta`; bare `/deploy` disabled (use `/alpha:deploy`, `/beta:deploy`).",
        ]
    );
    assert_eq!(
        registry.dispatch_stateless("/alpha:deploy prod"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "alpha".into(),
            command: "deploy".into(),
            args: "prod".into(),
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/beta:deploy staging"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "beta".into(),
            command: "deploy".into(),
            args: "staging".into(),
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/deploy"),
        Some(CommandEffect::SystemMessage(
            "unknown command: /deploy (try /help)".into()
        ))
    );
    assert_eq!(
        registry.dispatch_stateless("/status"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "alpha".into(),
            command: "status".into(),
            args: String::new(),
        })
    );

    let gamma = mock_plugin("gamma", vec![plugin_cmd("status", "Gamma status")]).await;
    let second = registry.register_plugin_commands(&[gamma]);

    assert_eq!(second.registered, 1);
    assert_eq!(
        second.warnings,
        vec![
            "Plugin command collision on `/status` between `alpha`, `gamma`; bare `/status` disabled (use `/alpha:status`, `/gamma:status`).",
        ]
    );
    assert_eq!(
        registry.dispatch_stateless("/status"),
        Some(CommandEffect::SystemMessage(
            "unknown command: /status (try /help)".into()
        ))
    );
    assert_eq!(
        registry.dispatch_stateless("/gamma:status"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "gamma".into(),
            command: "status".into(),
            args: String::new(),
        })
    );

    let delta = mock_plugin("delta", vec![plugin_cmd("deploy", "Delta deploy")]).await;
    let third = registry.register_plugin_commands(&[delta]);

    assert_eq!(third.registered, 1);
    assert_eq!(
        third.warnings,
        vec![
            "Plugin command collision on `/deploy` between `alpha`, `beta`, `delta`; bare `/deploy` disabled (use `/alpha:deploy`, `/beta:deploy`, `/delta:deploy`).",
        ]
    );
    assert_eq!(
        registry.dispatch_stateless("/deploy"),
        Some(CommandEffect::SystemMessage(
            "unknown command: /deploy (try /help)".into()
        ))
    );
    assert_eq!(
        registry.dispatch_stateless("/delta:deploy canary"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "delta".into(),
            command: "deploy".into(),
            args: "canary".into(),
        })
    );
}

#[tokio::test]
async fn register_plugin_commands_normalizes_names_and_overrides_skills() {
    let temp = TempDir::new().expect("tempdir");
    write_sample_skills(temp.path());
    let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));

    let messy = mock_plugin(
        "  My  Plugin ",
        vec![
            plugin_cmd("/  My  Cmd ", "Normalized command"),
            plugin_cmd("My Cmd", "Duplicate after normalization"),
            plugin_cmd(" /  ", "Empty command"),
            plugin_cmd("review", "Overrides review skill"),
        ],
    )
    .await;
    let empty_ns = mock_plugin("   ", vec![plugin_cmd("ignored", "Ignored")]).await;
    let duplicate_qualified =
        mock_plugin("My-Plugin", vec![plugin_cmd("My-Cmd", "Second plugin")]).await;

    let mut registry = CommandRegistry::with_builtins();
    assert_eq!(registry.register_skills(&skills), 1);

    let result = registry.register_plugin_commands(&[messy, empty_ns, duplicate_qualified]);

    assert_eq!(result.registered, 2);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("declared duplicate command `/My-Plugin:My-Cmd`"))
    );
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("declared a command with an empty name"))
    );
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("has an empty namespace"))
    );
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("`/My-Plugin:My-Cmd` collides with an existing command"))
    );
    assert!(result.warnings.contains(
        &"Plugin command collision on `/My-Cmd` between `  My  Plugin `, `My-Plugin`; bare `/My-Cmd` disabled (use `/My-Plugin:My-Cmd`)."
            .to_owned()
    ));

    assert_eq!(
        registry.dispatch_stateless("/My-Plugin:My-Cmd arg"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "  My  Plugin ".into(),
            command: "/  My  Cmd ".into(),
            args: "arg".into(),
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/My-Cmd"),
        Some(CommandEffect::SystemMessage(
            "unknown command: /My-Cmd (try /help)".into()
        ))
    );

    let expected_review = Some(CommandEffect::InvokePluginCommand {
        plugin: "  My  Plugin ".into(),
        command: "review".into(),
        args: "src".into(),
    });
    assert_eq!(registry.dispatch_stateless("/review src"), expected_review);
    assert_eq!(
        registry.dispatch_stateless("/My-Plugin:review src"),
        expected_review
    );
}

#[tokio::test]
async fn register_plugin_commands_validates_prequalified_and_does_not_alias_skipped() {
    let prequalified = mock_plugin(
        "provider",
        vec![
            plugin_cmd("custom:already", "Pre-qualified command"),
            plugin_cmd(":", "Bare colon"),
            plugin_cmd(":cmd", "Empty namespace segment"),
            plugin_cmd("ns:", "Empty command segment"),
        ],
    )
    .await;
    let colliding = mock_plugin(
        "custom",
        vec![plugin_cmd("already", "Collides with pre-qualified")],
    )
    .await;

    let mut registry = CommandRegistry::with_builtins();
    let result = registry.register_plugin_commands(&[prequalified, colliding]);

    assert_eq!(result.registered, 1);
    for invalid in [":", ":cmd", "ns:"] {
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains(&format!("invalid qualified name `{invalid}`"))),
            "missing warning for invalid qualified name `{invalid}`"
        );
        assert!(
            !registry.specs().iter().any(|spec| spec.name == invalid),
            "invalid qualified name `{invalid}` must not be registered"
        );
    }
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("`/custom:already` collides with an existing command"))
    );

    assert_eq!(
        registry.dispatch_stateless("/custom:already"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "provider".into(),
            command: "custom:already".into(),
            args: String::new(),
        })
    );
    assert_eq!(registry.aliases_for("custom:already"), [] as [&str; 0]);
    assert_eq!(
        registry.dispatch_stateless("/already"),
        Some(CommandEffect::SystemMessage(
            "unknown command: /already (try /help)".into()
        ))
    );
}

#[tokio::test]
async fn plugin_reload_builtin_and_clear_plugin_commands_restores_skills() {
    let mut registry = CommandRegistry::with_builtins();
    assert_eq!(
        registry.dispatch_stateless("/plugin reload"),
        Some(CommandEffect::Plugin(PluginCmd::Reload))
    );
    for invalid in ["/plugin", "/plugin status", "/plugin reload extra"] {
        assert_eq!(
            registry.dispatch_stateless(invalid),
            Some(CommandEffect::SystemMessage("usage: /plugin reload".into())),
            "input: {invalid}"
        );
    }

    let dir = TempDir::new().expect("tempdir");
    let skill_dir = dir.path().join("review");
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::write(
        skill_dir.join(SKILL_FILENAME),
        indoc! {"
            ---
            name: review
            description: Review code
            user-invocable: true
            ---
            Review carefully.
        "},
    )
    .expect("write skill");
    let skills = Arc::new(SkillRegistry::discover(&[dir.path().to_path_buf()]));
    assert_eq!(registry.register_skills(&skills), 1);

    let alpha = mock_plugin("alpha", vec![plugin_cmd("review", "Alpha review")]).await;
    let first = registry.register_plugin_commands(&[alpha]);
    assert_eq!(first.registered, 1);
    assert_eq!(first.warnings, Vec::<String>::new());

    let beta = mock_plugin("beta", vec![plugin_cmd("review", "Beta review")]).await;
    let contested = registry.register_plugin_commands(&[beta]);
    assert_eq!(contested.registered, 1);
    assert!(
        contested
            .warnings
            .iter()
            .any(|w| w.contains("bare `/review` disabled"))
    );

    registry.clear_plugin_commands();
    assert!(
        !registry
            .specs()
            .iter()
            .any(|spec| matches!(spec.source, CommandSource::Plugin(_)))
    );
    assert_eq!(registry.plugin_aliases(), vec![]);

    // Restoring skills re-registers `/review` as a skill command.
    assert_eq!(registry.register_skills(&skills), 1);
    assert!(matches!(
        registry.dispatch_stateless("/review"),
        Some(CommandEffect::SubmitPrompt(prompt)) if prompt.contains("Review carefully.")
    ));

    // Contested alias state was cleared, so a single plugin can reclaim `/review` cleanly.
    let gamma = mock_plugin("gamma", vec![plugin_cmd("review", "Gamma review")]).await;
    let fresh = registry.register_plugin_commands(&[gamma]);
    assert_eq!(fresh.registered, 1);
    assert_eq!(fresh.warnings, Vec::<String>::new());
    assert_eq!(
        registry.dispatch_stateless("/review"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "gamma".into(),
            command: "review".into(),
            args: String::new(),
        })
    );
}
