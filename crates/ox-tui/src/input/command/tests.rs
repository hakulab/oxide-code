use std::path::{Path, PathBuf};
use std::sync::Arc;

use indoc::indoc;
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use ox_core::test_support::TEST_MODEL;
use tempfile::TempDir;

use super::{
    CommandContext, CommandEffect, CommandExecution, CommandRegistry, CommandSource,
    ConcurrencyCmd, DaemonCommandSpec, LocalEffect, MouseCaptureCmd, PluginCmd,
    PluginCommandTarget, SideChatCmd,
};
use crate::app::TranscriptEntry;
use crate::input::overlay::Overlay;
use crate::test_support::{mock_plugin, plugin_cmd, write_test_skill};

#[test]
fn with_builtins_dispatches_overlay_and_session_commands() {
    let registry = CommandRegistry::with_builtins();
    let cases = [
        ("hello", None),
        (
            "/help",
            Some(CommandEffect::Local(LocalEffect::OpenHelp(None))),
        ),
        (
            "/help skill",
            Some(CommandEffect::Local(LocalEffect::OpenHelp(Some(
                "skill".into(),
            )))),
        ),
        (
            "/palette",
            Some(CommandEffect::Local(LocalEffect::OpenPalette)),
        ),
        (
            "/rewind",
            Some(CommandEffect::Local(LocalEffect::OpenRewind {
                prefill: true,
            })),
        ),
        (
            "/rewind --no-prefill",
            Some(CommandEffect::Local(LocalEffect::OpenRewind {
                prefill: false,
            })),
        ),
        (
            "/rewind --bad",
            Some(CommandEffect::system_message(
                "Unknown option for /rewind: --bad (usage: /rewind [--no-prefill])",
            )),
        ),
        ("/quit", Some(CommandEffect::Quit)),
        ("/exit", Some(CommandEffect::Quit)),
        ("/q", Some(CommandEffect::Quit)),
        ("/archive", Some(CommandEffect::ArchiveSession)),
        (
            "/unarchive",
            Some(CommandEffect::Local(LocalEffect::UnarchiveSession)),
        ),
        (
            "/context",
            Some(CommandEffect::Local(LocalEffect::OpenContext)),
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
fn with_builtins_dispatches_conversation_and_error_commands() {
    let registry = CommandRegistry::with_builtins();
    let cases = [
        (
            "/btw",
            Some(CommandEffect::system_message("Usage: /btw <question>")),
        ),
        (
            "/btw   why does this borrow fail?  ",
            Some(CommandEffect::AskSideQuestion(
                "why does this borrow fail?".into(),
            )),
        ),
        ("/clear", Some(CommandEffect::ClearTranscript)),
        ("/clear-screen", Some(CommandEffect::ClearScreen(None))),
        ("/clear-screen 3", Some(CommandEffect::ClearScreen(Some(3)))),
        (
            "/clear-screen nope",
            Some(CommandEffect::system_message(
                "Invalid turn count for /clear-screen: nope (usage: /clear-screen [turns])",
            )),
        ),
        ("/compact", Some(CommandEffect::Compact(None))),
        (
            "/compact   preserve error handling details  ",
            Some(CommandEffect::Compact(Some(
                "preserve error handling details".into(),
            ))),
        ),
        ("/recap", Some(CommandEffect::Recap)),
        ("/fork", Some(CommandEffect::Fork(None))),
        ("/fork 1", Some(CommandEffect::Fork(Some(0)))),
        ("/fork 2", Some(CommandEffect::Fork(Some(1)))),
        (
            "/fork 0",
            Some(CommandEffect::system_message(
                "Invalid turn number for /fork: 0 (expected a positive integer, usage: /fork [turn])",
            )),
        ),
        (
            "/fork nope",
            Some(CommandEffect::system_message(
                "Invalid turn number for /fork: nope (expected a positive integer, usage: /fork [turn])",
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
            Some(CommandEffect::system_message(
                "unknown command: /nope (try /help)",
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
fn mouse_command_parses_toggle_on_off_case_insensitively_and_rejects_invalid_args() {
    let registry = CommandRegistry::with_builtins();
    let cases = [
        (
            "/mouse",
            Some(CommandEffect::MouseCapture(MouseCaptureCmd::Toggle)),
        ),
        (
            "/mouse toggle",
            Some(CommandEffect::MouseCapture(MouseCaptureCmd::Toggle)),
        ),
        (
            "/mouse   ToGgLe  ",
            Some(CommandEffect::MouseCapture(MouseCaptureCmd::Toggle)),
        ),
        (
            "/mouse on",
            Some(CommandEffect::MouseCapture(MouseCaptureCmd::Enable)),
        ),
        (
            "/mouse ON",
            Some(CommandEffect::MouseCapture(MouseCaptureCmd::Enable)),
        ),
        (
            "/mouse off",
            Some(CommandEffect::MouseCapture(MouseCaptureCmd::Disable)),
        ),
        (
            "/mouse Off",
            Some(CommandEffect::MouseCapture(MouseCaptureCmd::Disable)),
        ),
        (
            "/mouse bogus",
            Some(CommandEffect::system_message(
                "Invalid arguments for /mouse: bogus (usage: /mouse [on | off | toggle])",
            )),
        ),
        (
            "/mouse on extra",
            Some(CommandEffect::system_message(
                "Invalid arguments for /mouse: on extra (usage: /mouse [on | off | toggle])",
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
fn model_and_effort_commands_dispatch_optional_arguments_and_errors() {
    let registry = CommandRegistry::with_builtins();
    let cases = [
        ("/model", Some(CommandEffect::Model(None))),
        (
            "/model fast",
            Some(CommandEffect::Model(Some("fast".into()))),
        ),
        ("/effort", Some(CommandEffect::Effort(None))),
        (
            "/effort high",
            Some(CommandEffect::Effort(Some(
                ox_core::client::ReasoningEffort::High,
            ))),
        ),
        (
            "/effort invalid",
            Some(CommandEffect::system_message(
                "invalid reasoning effort `invalid`: expected one of off, low, medium, high, xhigh, max",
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
fn register_allows_custom_commands_and_overlays() {
    let mut registry = CommandRegistry::with_builtins();
    registry.register("pick", "Open a selector overlay", |args| {
        CommandEffect::Local(LocalEffect::OpenOverlay(Overlay::select(
            args,
            vec!["one".into(), "two".into()],
        )))
    });

    assert_eq!(
        registry.dispatch_stateless("/pick Choose"),
        Some(CommandEffect::Local(LocalEffect::OpenOverlay(
            Overlay::select("Choose", vec!["one".into(), "two".into()])
        )))
    );
    assert!(registry.specs().iter().any(|spec| spec.name == "pick"));
}

#[test]
fn register_alias_and_aliases_for_resolve_custom_and_help_aliases() {
    let mut registry = CommandRegistry::with_builtins();
    registry.register("pick", "Open a selector overlay", |args| {
        CommandEffect::Local(LocalEffect::OpenOverlay(Overlay::select(
            args,
            vec!["one".into(), "two".into()],
        )))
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
        Some(CommandEffect::Local(LocalEffect::OpenOverlay(
            Overlay::select("Choose", vec!["one".into(), "two".into()])
        )))
    );

    assert_eq!(
        registry.dispatch_stateless("/h"),
        Some(CommandEffect::Local(LocalEffect::OpenHelp(None)))
    );
    assert_eq!(
        registry.dispatch_stateless("/h quit"),
        Some(CommandEffect::Local(LocalEffect::OpenHelp(Some(
            "quit".into()
        ))))
    );
    assert_eq!(registry.aliases_for("help"), vec!["h"]);

    assert_eq!(
        registry.dispatch_stateless("/dangling"),
        Some(CommandEffect::system_message(
            "unknown command: /dangling (try /help)"
        ))
    );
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
    assert!(
        registry
            .specs()
            .iter()
            .any(|spec| spec.name == "review"
                && spec.description == "Review changes for correctness")
    );
    assert!(!registry.specs().iter().any(|spec| spec.name == "always-on"));
    assert!(!registry.specs().iter().any(|spec| spec.name == "hidden"));

    assert_eq!(
        registry.dispatch_stateless("/review"),
        Some(CommandEffect::SubmitPrompt {
            text: indoc! {r#"
                <skill name="review">
                Inspect all modified files carefully.
                </skill>"#
            }
            .into(),
            loaded_skills: vec!["review".into()],
            display_text: Some("/review".into()),
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/review focus on error handling"),
        Some(CommandEffect::SubmitPrompt {
            text: indoc! {r#"
                <skill name="review">
                Inspect all modified files carefully.
                </skill>

                focus on error handling"#
            }
            .into(),
            loaded_skills: vec!["review".into()],
            display_text: Some("/review focus on error handling".into()),
        })
    );

    std::fs::remove_file(temp.path().join("review").join(SKILL_FILENAME))
        .expect("remove skill file");
    let Some(CommandEffect::Local(LocalEffect::SystemMessage(err))) =
        registry.dispatch_stateless("/review")
    else {
        panic!("expected error system message");
    };
    assert!(err.contains("failed to load skill `review`"));
}

#[test]
fn copy_slash_command_parses_message_and_code_block_variants() {
    let registry = CommandRegistry::with_builtins();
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
        now_secs: 0,
        command_prefix: '/',
    };

    assert!(matches!(
        registry.dispatch("/copy", &ctx),
        Some(CommandEffect::CopyToClipboard(text)) if text.contains("fn one()")
    ));
    assert!(matches!(
        registry.dispatch("/copy code", &ctx),
        Some(CommandEffect::Local(LocalEffect::OpenCodeBlockPicker(blocks))) if blocks.len() == 2
    ));
    assert_eq!(
        registry.dispatch("/copy code 2", &ctx),
        Some(CommandEffect::CopyToClipboard("def two(): pass\n".into()))
    );
    assert!(matches!(
        registry.dispatch("/copy code 0", &ctx),
        Some(CommandEffect::Local(LocalEffect::SystemMessage(msg))) if msg.contains("Invalid code block index")
    ));
    assert!(matches!(
        registry.dispatch("/copy invalid", &ctx),
        Some(CommandEffect::Local(LocalEffect::SystemMessage(msg))) if msg.contains("usage: /copy [code [n]]")
    ));
}

#[test]
fn export_slash_command_handles_empty_default_and_explicit_paths() {
    let registry = CommandRegistry::with_builtins();
    let empty_ctx = CommandContext {
        entries: &[],
        model: TEST_MODEL,
        session_id: None,
        cwd: None,
        now_secs: 1_700_000_000,
        command_prefix: '/',
    };
    assert_eq!(
        registry.dispatch("/export", &empty_ctx),
        Some(CommandEffect::system_message("Nothing to export yet."))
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
        now_secs: 1_700_000_000,
        command_prefix: '/',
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

#[test]
fn builtin_command_usage_and_errors_honor_custom_command_prefix() {
    let registry = CommandRegistry::with_builtins();
    let ctx = CommandContext {
        entries: &[],
        model: TEST_MODEL,
        session_id: None,
        cwd: None,
        now_secs: 0,
        command_prefix: ':',
    };

    let cases = [
        (":btw", "Usage: :btw <question>"),
        (":clear-screen bogus", "usage: :clear-screen [turns]"),
        (":copy bad", "usage: :copy [code [n]]"),
        (":copy code 0", "usage: :copy [code [n]]"),
        (":diff bogus", "usage: :diff [close | refresh]"),
        (":doctor extra", "Usage: :doctor"),
        (":fork 0", "usage: :fork [turn]"),
        (":history bogus", "Usage: :history [clear [--all]]"),
        (":mouse bogus", "usage: :mouse [on | off | toggle]"),
        (":plugin bogus", "Usage: :plugin [reload]"),
        (":rewind bogus", "usage: :rewind [--no-prefill]"),
        (
            ":does-not-exist",
            "unknown command: :does-not-exist (try :help)",
        ),
    ];

    for (input, expected) in cases {
        let Some(CommandEffect::Local(LocalEffect::SystemMessage(msg))) =
            registry.dispatch(input, &ctx)
        else {
            panic!("expected system message for {input:?}");
        };
        assert!(
            msg.contains(expected),
            "input {input:?}: expected {expected:?} in {msg:?}"
        );
    }
}

#[tokio::test]
async fn register_plugin_commands_registers_canonical_names_and_protects_builtins() {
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
    assert_eq!(registry.register_plugin_commands(&[stats_plugin]), 5);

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

    assert_eq!(
        registry.dispatch_stateless("/help"),
        Some(CommandEffect::Local(LocalEffect::OpenHelp(None)))
    );
    assert_eq!(
        registry.dispatch_stateless("/context"),
        Some(CommandEffect::Local(LocalEffect::OpenContext))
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
        Some(&CommandSource::Plugin(PluginCommandTarget {
            plugin: "ox-stats".into(),
            command: "stats".into(),
        }))
    );
    assert_eq!(registry.aliases_for("ox-stats:stats"), [] as [&str; 0]);
    assert!(
        registry
            .specs()
            .iter()
            .any(|spec| spec.name == "ox-stats:help")
    );
}

#[tokio::test]
async fn dispatch_resolves_unique_plugin_suffix_and_reports_ambiguous_suffix() {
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
    assert_eq!(registry.register_plugin_commands(&[alpha, beta]), 3);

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
        registry.dispatch_stateless("/deploy prod"),
        Some(CommandEffect::system_message(
            "Ambiguous command `/deploy`, matches: /alpha:deploy, /beta:deploy."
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
    assert_eq!(registry.register_plugin_commands(&[gamma]), 1);
    assert_eq!(
        registry.dispatch_stateless("/status"),
        Some(CommandEffect::system_message(
            "Ambiguous command `/status`, matches: /alpha:status, /gamma:status."
        ))
    );

    let delta = mock_plugin("delta", vec![plugin_cmd("deploy", "Delta deploy")]).await;
    assert_eq!(registry.register_plugin_commands(&[delta]), 1);
    assert_eq!(
        registry.dispatch_stateless("/deploy"),
        Some(CommandEffect::system_message(
            "Ambiguous command `/deploy`, matches: /alpha:deploy, /beta:deploy, /delta:deploy."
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
async fn register_plugin_commands_normalizes_names_and_preserves_exact_skills() {
    let temp = TempDir::new().expect("tempdir");
    write_sample_skills(temp.path());
    let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));

    let messy = mock_plugin(
        "  My  Plugin ",
        vec![
            plugin_cmd("/  My  Cmd ", "Normalized command"),
            plugin_cmd("My Cmd", "Duplicate after normalization"),
            plugin_cmd(" /  ", "Empty command"),
            plugin_cmd("review", "Plugin review command"),
        ],
    )
    .await;
    let empty_ns = mock_plugin("   ", vec![plugin_cmd("ignored", "Ignored")]).await;
    let duplicate_qualified =
        mock_plugin("My-Plugin", vec![plugin_cmd("My-Cmd", "Second plugin")]).await;

    let mut registry = CommandRegistry::with_builtins();
    assert_eq!(registry.register_skills(&skills), 1);

    assert_eq!(
        registry.register_plugin_commands(&[messy, empty_ns, duplicate_qualified]),
        2
    );

    let expected_my_cmd = Some(CommandEffect::InvokePluginCommand {
        plugin: "  My  Plugin ".into(),
        command: "/  My  Cmd ".into(),
        args: "arg".into(),
    });
    assert_eq!(
        registry.dispatch_stateless("/My-Plugin:My-Cmd arg"),
        expected_my_cmd
    );
    assert_eq!(registry.dispatch_stateless("/My-Cmd arg"), expected_my_cmd);

    assert!(matches!(
        registry.dispatch_stateless("/review src"),
        Some(CommandEffect::SubmitPrompt {
            text,
            loaded_skills,
            display_text,
        }) if text.contains(r#"<skill name="review">"#)
            && loaded_skills == vec!["review"]
            && display_text.as_deref() == Some("/review src")
    ));
    assert_eq!(
        registry.dispatch_stateless("/My-Plugin:review src"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "  My  Plugin ".into(),
            command: "review".into(),
            args: "src".into(),
        })
    );
}

#[tokio::test]
async fn register_plugin_commands_validates_prequalified_and_resolves_unique_suffix() {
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
    assert_eq!(
        registry.register_plugin_commands(&[prequalified, colliding]),
        1
    );

    for invalid in [":", ":cmd", "ns:"] {
        assert!(
            !registry.specs().iter().any(|spec| spec.name == invalid),
            "invalid qualified name `{invalid}` must not be registered"
        );
    }

    let expected = Some(CommandEffect::InvokePluginCommand {
        plugin: "provider".into(),
        command: "custom:already".into(),
        args: String::new(),
    });
    assert_eq!(registry.dispatch_stateless("/custom:already"), expected);
    assert_eq!(registry.aliases_for("custom:already"), [] as [&str; 0]);
    assert_eq!(registry.dispatch_stateless("/already"), expected);
}

#[tokio::test]
async fn plugin_reload_builtin_and_clear_plugin_commands_keep_skills_intact() {
    let mut registry = CommandRegistry::with_builtins();
    assert_eq!(
        registry.dispatch_stateless("/plugin"),
        Some(CommandEffect::Plugin(PluginCmd::Status))
    );
    assert_eq!(
        registry.dispatch_stateless("/plugin reload"),
        Some(CommandEffect::Plugin(PluginCmd::Reload))
    );
    for invalid in ["/plugin status", "/plugin reload extra"] {
        assert_eq!(
            registry.dispatch_stateless(invalid),
            Some(CommandEffect::system_message("Usage: /plugin [reload]")),
            "input: {invalid}"
        );
    }

    let dir = TempDir::new().expect("tempdir");
    write_test_skill(
        dir.path(),
        "review",
        indoc! {"
            ---
            name: review
            description: Review code
            user-invocable: true
            ---
            Review carefully.
        "},
    );
    let skills = Arc::new(SkillRegistry::discover(&[dir.path().to_path_buf()]));
    assert_eq!(registry.register_skills(&skills), 1);

    let alpha = mock_plugin("alpha", vec![plugin_cmd("review", "Alpha review")]).await;
    assert_eq!(registry.register_plugin_commands(&[alpha]), 1);
    assert!(matches!(
        registry.dispatch_stateless("/review"),
        Some(CommandEffect::SubmitPrompt {
            text,
            loaded_skills,
            display_text,
        }) if text.contains("Review carefully.")
            && loaded_skills == vec!["review"]
            && display_text.as_deref() == Some("/review")
    ));
    assert_eq!(
        registry.dispatch_stateless("/alpha:review"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "alpha".into(),
            command: "review".into(),
            args: String::new(),
        })
    );

    registry.clear_plugin_commands();
    assert!(
        !registry
            .specs()
            .iter()
            .any(|spec| matches!(spec.source, CommandSource::Plugin(_)))
    );
    assert!(matches!(
        registry.dispatch_stateless("/review"),
        Some(CommandEffect::SubmitPrompt {
            text,
            loaded_skills,
            display_text,
        }) if text.contains("Review carefully.")
            && loaded_skills == vec!["review"]
            && display_text.as_deref() == Some("/review")
    ));

    let gamma = mock_plugin("gamma", vec![plugin_cmd("stats", "Gamma stats")]).await;
    assert_eq!(registry.register_plugin_commands(&[gamma]), 1);
    assert_eq!(
        registry.dispatch_stateless("/stats"),
        Some(CommandEffect::InvokePluginCommand {
            plugin: "gamma".into(),
            command: "stats".into(),
            args: String::new(),
        })
    );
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
fn login_builtin_parses_provider_device_and_no_browser_flags() {
    let registry = CommandRegistry::with_builtins();
    assert_eq!(
        registry.dispatch_stateless("/login"),
        Some(CommandEffect::Login {
            provider: None,
            device: false,
            no_browser: false,
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/login openai-sub --device"),
        Some(CommandEffect::Login {
            provider: Some("openai-sub".to_owned()),
            device: true,
            no_browser: false,
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/login --device --no-browser openai-sub"),
        Some(CommandEffect::Login {
            provider: Some("openai-sub".to_owned()),
            device: true,
            no_browser: true,
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/login --unknown"),
        Some(CommandEffect::system_message(
            "Unknown option for /login: --unknown (usage: /login [provider] [--device] [--no-browser])"
        ))
    );
    assert_eq!(
        registry.dispatch_stateless("/login one two"),
        Some(CommandEffect::system_message(
            "Usage: /login [provider] [--device] [--no-browser]"
        ))
    );
}

#[test]
fn replace_daemon_commands_registers_plugin_commands_as_immediate_and_resolves_suffix() {
    let mut registry = CommandRegistry::with_builtins();
    let count = registry.replace_daemon_commands(vec![
        DaemonCommandSpec {
            name: "ox-plugin-stats:stats".to_owned(),
            description: "Show usage stats".to_owned(),
            usage: Some("[range]".to_owned()),
            requires_args: false,
            plugin_target: Some(PluginCommandTarget {
                plugin: "ox-plugin-stats".to_owned(),
                command: "stats".to_owned(),
            }),
        },
        DaemonCommandSpec {
            name: "deploy:release".to_owned(),
            description: "Deploy target".to_owned(),
            usage: Some("[flag] <target>".to_owned()),
            requires_args: true,
            plugin_target: Some(PluginCommandTarget {
                plugin: "deploy".to_owned(),
                command: "release".to_owned(),
            }),
        },
        DaemonCommandSpec {
            name: "review".to_owned(),
            description: "Review changes".to_owned(),
            usage: None,
            requires_args: true,
            plugin_target: None,
        },
        DaemonCommandSpec {
            name: "ns:skill".to_owned(),
            description: "Colon-named skill without plugin metadata".to_owned(),
            usage: None,
            requires_args: false,
            plugin_target: None,
        },
    ]);
    assert_eq!(count, 4);

    let stats_spec = registry
        .specs()
        .into_iter()
        .find(|spec| spec.name == "ox-plugin-stats:stats")
        .expect("stats spec");
    assert_eq!(
        stats_spec.source,
        CommandSource::Plugin(PluginCommandTarget {
            plugin: "ox-plugin-stats".to_owned(),
            command: "stats".to_owned(),
        })
    );
    assert!(!stats_spec.requires_args);
    assert_eq!(stats_spec.execution, CommandExecution::Immediate);

    let deploy_spec = registry
        .specs()
        .into_iter()
        .find(|spec| spec.name == "deploy:release")
        .expect("deploy spec");
    assert!(deploy_spec.requires_args);
    assert_eq!(deploy_spec.usage.as_deref(), Some("[flag] <target>"));

    let review_spec = registry
        .specs()
        .into_iter()
        .find(|spec| spec.name == "review")
        .expect("review spec");
    assert!(review_spec.requires_args);

    let expected_stats = Some(CommandEffect::InvokePluginCommand {
        plugin: "ox-plugin-stats".to_owned(),
        command: "stats".to_owned(),
        args: "week".to_owned(),
    });
    assert_eq!(
        registry.dispatch_stateless("/ox-plugin-stats:stats week"),
        expected_stats
    );
    assert_eq!(registry.dispatch_stateless("/stats week"), expected_stats);

    assert_eq!(
        registry.dispatch_stateless("/review diff"),
        Some(CommandEffect::SubmitPrompt {
            text: "/review diff".to_owned(),
            loaded_skills: Vec::new(),
            display_text: None,
        })
    );
    assert_eq!(
        registry.dispatch_stateless("/ns:skill check"),
        Some(CommandEffect::SubmitPrompt {
            text: "/ns:skill check".to_owned(),
            loaded_skills: Vec::new(),
            display_text: None,
        })
    );
}

#[test]
fn builtins_only_mark_btw_as_requires_args() {
    let registry = CommandRegistry::with_builtins();
    let requiring_args: Vec<&str> = registry
        .specs()
        .into_iter()
        .filter(|spec| spec.requires_args)
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(requiring_args, vec!["btw"]);
}

#[test]
fn concurrency_slash_command_parses_show_set_and_invalid_values() {
    let registry = CommandRegistry::with_builtins();
    let spec = registry
        .specs()
        .into_iter()
        .find(|spec| spec.name == "concurrency")
        .expect("concurrency spec");
    assert_eq!(spec.usage.as_deref(), Some("[N | unlimited]"));
    assert_eq!(spec.execution, CommandExecution::Immediate);

    assert_eq!(
        registry.dispatch_stateless("/concurrency"),
        Some(CommandEffect::Concurrency(ConcurrencyCmd::Show))
    );
    assert_eq!(
        registry.dispatch_stateless("/concurrency   "),
        Some(CommandEffect::Concurrency(ConcurrencyCmd::Show))
    );
    assert_eq!(
        registry.dispatch_stateless("/concurrency 4"),
        Some(CommandEffect::Concurrency(ConcurrencyCmd::Set(Some(4))))
    );
    assert_eq!(
        registry.dispatch_stateless("/concurrency unlimited"),
        Some(CommandEffect::Concurrency(ConcurrencyCmd::Set(None)))
    );
    assert_eq!(
        registry.dispatch_stateless("/concurrency UNLIMITED"),
        Some(CommandEffect::Concurrency(ConcurrencyCmd::Set(None)))
    );

    for bad in ["/concurrency 0", "/concurrency -1", "/concurrency abc"] {
        assert!(
            matches!(
                registry.dispatch_stateless(bad),
                Some(CommandEffect::Local(LocalEffect::SystemMessage(msg)))
                    if msg.contains("invalid concurrency value")
            ),
            "expected system error message for `{bad}`"
        );
    }
}
