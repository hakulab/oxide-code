use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use ox_core::agent::{
    AgentEvent, AgentStopReason, SteeringMessage, SteeringMode, steering_channel,
};
use ox_core::catalog::ModelCatalog;
use ox_core::client::{ReasoningEffort, StopReason, Wire};
use ox_core::config::{ModelConfig, ProviderConfig, ProviderWire};
use ox_core::hooks::PermissionDecision;
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginCommand, PluginCommandArg};
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget};
use ox_core::test_support::{
    ScriptedPlugin, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, TEST_PROVIDER,
};
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, LOAD_TOOL_SCHEMAS_NAME};
use ox_protocol::plugin::{
    PluginCapabilities, PluginManifest, PluginServiceState, PluginServiceStatus,
};
use tempfile::TempDir;

use super::super::{
    App, AppAction, DaemonModelOption, FullscreenMode, PluginLoadKind, TranscriptEntry,
};
use super::{alt, ctrl, key, test_app, type_text};
use crate::input::command::{DaemonCommandSpec, PluginCommandTarget};
use crate::input::keymap::{CommandId, KeyChord, KeySequence};
use crate::input::overlay::Overlay;
use crate::notices::{NoticeLifetime, NoticeSeverity};
use crate::permissions::PendingPermissionRequest;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::style::config::TuiConfig;
use crate::test_support::{mock_plugin, plugin_cmd};

#[test]
fn daemon_commands_with_inline_trigger_populate_skill_count() {
    let mut app = test_app().with_daemon_mode(true);
    assert_eq!(app.skill_count(), 0);

    app.set_daemon_commands(vec![DaemonCommandSpec {
        name: "skills:review".to_owned(),
        description: "Daemon review".to_owned(),
        usage: None,
        requires_args: false,
        plugin_target: Some(PluginCommandTarget {
            plugin: "skills".to_owned(),
            command: "review".to_owned(),
        }),
        inline_trigger: Some("$".to_owned()),
    }]);
    assert_eq!(app.skill_count(), 1);

    type_text(&mut app, "/review crates/ox-tui");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::InvokePluginCommand {
            plugin: "skills".to_owned(),
            command: "review".to_owned(),
            args: "crates/ox-tui".to_owned(),
        })
    );
}

#[test]
fn fork_command_emits_action() {
    let mut app =
        test_app().with_messages(vec![Message::user("hello"), Message::assistant("hi there")]);

    type_text(&mut app, "/fork 1");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Fork {
            turn_index: Some(0),
            prefill: None,
        })
    );

    type_text(&mut app, "/fork 0");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("Invalid turn number for /fork: 0")
    ));
}

#[test]
fn shell_prefix_dispatches_commands_and_records_results() {
    let mut inverted_cfg = TuiConfig::default();
    inverted_cfg.input.triggers.shell_inject_default = false;

    let cases = [
        (
            "default single bang injects",
            true,
            "!echo hi",
            Some(("echo hi", true)),
        ),
        (
            "default double bang stays local",
            true,
            "!!pwd",
            Some(("pwd", false)),
        ),
        ("empty single bang", true, "!", None),
        ("empty double bang", true, "!!", None),
        ("whitespace-only bang", true, "!   ", None),
        (
            "inverted single bang stays local",
            false,
            "!echo local",
            Some(("echo local", false)),
        ),
        (
            "inverted double bang injects",
            false,
            "!!echo inject",
            Some(("echo inject", true)),
        ),
    ];

    for (name, default_inject, input, expected) in cases {
        let mut app = if default_inject {
            test_app()
        } else {
            test_app().with_tui_config(inverted_cfg.clone())
        };
        app.set_input(input.into());
        let expected_action = expected.map(|(command, inject)| AppAction::RunShell {
            command: command.into(),
            inject,
        });
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            expected_action,
            "{name}"
        );
    }

    let mut app = test_app();
    app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
    assert_eq!(app.messages().len(), 1);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::Shell {
            command: "echo hi".into(),
            output: "hi".into(),
            exit_code: Some(0),
            injected: true,
        })
    );

    app.record_shell_result("pwd".into(), "/tmp".into(), Some(0), false);
    assert_eq!(app.messages().len(), 1);
}

#[test]
fn injected_shell_rejected_while_busy_or_compacting_but_non_injected_allowed() {
    for (label, begin_busy) in [
        (
            "active turn",
            (|app: &mut App| {
                _ = app.submit_user_message("working".into(), Vec::new());
            }) as fn(&mut App),
        ),
        (
            "manual compaction",
            (|app: &mut App| {
                app.begin_manual_compaction();
            }) as fn(&mut App),
        ),
    ] {
        let mut app = test_app();
        begin_busy(&mut app);

        app.set_input("!echo blocked".into());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            None,
            "{label}: injected !cmd must be rejected while busy"
        );
        assert_eq!(
            app.input(),
            "!echo blocked",
            "{label}: rejected !cmd should leave composer text intact"
        );
        let notice = app
            .notices()
            .get(crate::app::BUSY_COMMAND_NOTICE_KEY)
            .expect("busy warning notice");
        assert!(
            notice.message.contains("!!cmd"),
            "{label}: notice should suggest non-injected !!cmd, got: {}",
            notice.message
        );

        app.set_input("!!echo allowed".into());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::RunShell {
                command: "echo allowed".into(),
                inject: false,
            }),
            "{label}: non-injected !!cmd must still run while busy"
        );
    }

    let mut inverted_cfg = TuiConfig::default();
    inverted_cfg.input.triggers.shell_inject_default = false;
    let mut app = test_app().with_tui_config(inverted_cfg);
    _ = app.submit_user_message("working".into(), Vec::new());

    app.set_input("!!echo blocked".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        None,
        "shell_inject_default = false: double-bang injected command must be rejected while busy"
    );
    let notice = app
        .notices()
        .get(crate::app::BUSY_COMMAND_NOTICE_KEY)
        .expect("busy warning notice");
    assert!(
        notice.message.contains("use !cmd to run without injecting"),
        "shell_inject_default = false notice should suggest single-prefix !cmd, got: {}",
        notice.message
    );
    assert_eq!(
        {
            app.set_input("!echo allowed".into());
            app.handle_key(key(KeyCode::Enter))
        },
        Some(AppAction::RunShell {
            command: "echo allowed".into(),
            inject: false,
        }),
        "shell_inject_default = false: single-bang local command must still run while busy"
    );
}

#[test]
fn completion_popup_navigation_and_set_input_clear_trigger() {
    let mut popup_app = test_app();
    type_text(&mut popup_app, "/");
    assert!(popup_app.active_trigger().is_some());
    let first = popup_app.active_trigger().unwrap().selected;
    popup_app.handle_key(key(KeyCode::Down));
    assert_eq!(popup_app.active_trigger().unwrap().selected, first + 1);
    popup_app.handle_key(key(KeyCode::Up));
    assert_eq!(popup_app.active_trigger().unwrap().selected, first);

    popup_app.handle_key(key('h'));
    assert_eq!(popup_app.input(), "/h");
    assert!(popup_app.active_trigger().is_some());

    popup_app.handle_key(key(KeyCode::Esc));
    assert!(popup_app.active_trigger().is_none());

    popup_app.handle_key(key('e'));
    assert!(popup_app.active_trigger().is_some());
    popup_app.set_input("x".into());
    assert!(popup_app.active_trigger().is_none());
    assert_eq!(
        popup_app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            content: vec![ContentBlock::Text {
                text: "x".into(),
                citations: Vec::new()
            }],
            context_tags: Vec::new(),
            display_content: None,
        })
    );
}

#[test]
fn completion_acceptance_mid_line_preserves_trailing_suffix_and_cursor() {
    let temp = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("create src");
    std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");

    let mut app = test_app().with_cwd(temp.path().to_string_lossy());
    app.set_input("check @m for bugs".into());
    for _ in 0.." for bugs".len() {
        app.handle_key(key(KeyCode::Left));
    }
    app.handle_key(key('a'));
    assert!(app.active_trigger().is_some());

    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "check @src/main.rs  for bugs");
    assert_eq!(app.cursor(), "check @src/main.rs ".len());
    assert!(app.active_trigger().is_none());
}

#[test]
fn file_trigger_enter_accepts_partial_token_and_submits_exact_match() {
    let temp = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("create src");
    std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");

    let mut app = test_app().with_cwd(temp.path().to_string_lossy());
    type_text(&mut app, "inspect @src/ma");
    assert!(app.active_trigger().is_some());

    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.input(), "inspect @src/main.rs ");
    assert!(app.active_trigger().is_none());

    app.set_input(String::new());
    type_text(&mut app, "inspect @src/main.rs");
    assert!(app.active_trigger().is_some());

    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            content: vec![ContentBlock::Text {
                text: "inspect @src/main.rs".into(),
                citations: Vec::new(),
            }],
            context_tags: Vec::new(),
            display_content: None,
        })
    );
    assert!(app.active_trigger().is_none());
    assert_eq!(app.input(), "");
}

#[test]
fn copy_command_copies_last_assistant_message_or_reports_empty() {
    let mut app = test_app();
    app.set_input("/copy".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Nothing to copy yet.".into()))
    );

    app.apply_agent_event(AgentEvent::TextDelta("First answer".into()));
    app.submit_user_message("follow up".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("Second **answer**".into()));

    app.set_input("/copy".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::CopyToClipboard("Second **answer**".into()))
    );
}

#[test]
fn copy_code_copies_single_block_directly_and_falls_back_to_earlier_assistant() {
    let mut app = test_app();
    app.set_input("/copy code".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("No code blocks found.".into()))
    );

    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            Here is code:
            ```rust
            let x = 42;
            ```
        "}
        .into(),
    ));
    app.submit_user_message("thanks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("You're welcome!".into()));

    app.set_input("/copy code".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::CopyToClipboard("let x = 42;\n".into()))
    );
}

#[test]
fn copy_code_opens_picker_for_multiple_blocks_and_supports_direct_index() {
    let mut app = test_app();
    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            First:
            ```rust
            fn one() {}
            ```
            Second:
            ```python
            print(2)
            print(3)
            ```
        "}
        .into(),
    ));

    app.set_input("/copy code 2".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::CopyToClipboard("print(2)\nprint(3)\n".into()))
    );

    app.set_input("/copy code 9".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Code block #9 not found (available: 1..=2).".into()
        ))
    );

    app.set_input("/copy code".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select { title, list, .. })
            if title == "Copy code block"
                && list.items.len() == 2
                && list.items[0].label.contains("[rust]")
                && list.items[0].label.contains("fn one() {}")
                && list.items[0].label.contains("(1 line)")
                && list.items[1].label.contains("[python]")
                && list.items[1].label.contains("print(2)")
                && list.items[1].label.contains("(2 lines)")
    ));

    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::CopyToClipboard("print(2)\nprint(3)\n".into()))
    );
    assert!(app.overlay().is_none());
}

#[test]
fn compact_command_dispatches_with_optional_instructions() {
    let mut app = test_app();
    app.set_input("/compact".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Compact(None))
    );

    app.set_input("/compact focus on tests".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Compact(Some("focus on tests".into())))
    );
}

#[test]
fn busy_guards_reject_mutating_slash_commands() {
    let cases = [
        ("/clear", "Cannot clear transcript while the agent is busy."),
        ("/fork", "Cannot fork session while the agent is busy."),
        ("/rewind", "Cannot rewind while the agent is busy."),
        (
            "/resume session-1",
            "Cannot resume session while the agent is busy.",
        ),
    ];

    for (cmd, expected_notice) in cases {
        let mut app = test_app();
        app.submit_user_message("working".into(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta("streaming ".into()));
        let entry_count = app.entries().len();

        app.set_input(cmd.into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None, "{cmd}");
        assert!(app.fullscreen().is_none(), "{cmd}");
        assert_eq!(
            app.entries().len(),
            entry_count,
            "{cmd} should not split the transcript with a system entry"
        );
        let notice = app
            .notices()
            .primary()
            .unwrap_or_else(|| panic!("{cmd} should emit a transient busy notice"));
        assert_eq!(notice.severity, NoticeSeverity::Warn, "{cmd}");
        assert_eq!(notice.message, expected_notice, "{cmd}");

        app.apply_agent_event(AgentEvent::TextDelta("continues".into()));
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::Assistant("streaming continues".into())),
            "{cmd} should leave the streaming assistant bubble intact"
        );
    }
}

#[test]
fn compact_queues_while_busy_updates_focus_and_clears_on_cancel() {
    let mut app = test_app();
    app.submit_user_message("working".into(), Vec::new());
    let entry_count = app.entries().len();

    app.set_input("/compact".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.pending_compact().map(|p| p.focus.as_deref()),
        Some(None)
    );
    assert_eq!(app.entries().len(), entry_count);
    let notice = app
        .notices()
        .primary()
        .expect("queuing /compact should emit a notice");
    assert_eq!(notice.severity, NoticeSeverity::Info);
    assert_eq!(notice.lifetime, NoticeLifetime::Persistent);
    assert_eq!(notice.action_hint.as_deref(), Some("Esc to cancel"));
    assert_eq!(
        notice.message,
        "Queued /compact for after the current turn."
    );

    app.set_input("/compact focus on tests".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.pending_compact().map(|p| p.focus.as_deref()),
        Some(Some("focus on tests"))
    );
    assert_eq!(
        app.notices().primary().map(|n| n.message.as_str()),
        Some("Updated queued /compact for after the current turn.")
    );

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.pending_compact(), None);

    app.set_input("/compact keep errors".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.pending_compact().map(|p| p.focus.as_deref()),
        Some(Some("keep errors"))
    );
    assert_eq!(app.handle_key(ctrl('c')), Some(AppAction::InterruptTurn));
    assert_eq!(app.pending_compact(), None);
}

#[test]
fn active_permission_overlay_blocks_non_permission_overlays_with_notice() {
    let mut app = test_app();
    let (reply_tx, mut rx) = tokio::sync::oneshot::channel();
    let request = PendingPermissionRequest::new(
        "bash",
        serde_json::json!({ "command": "rm -rf build" }),
        Some("destructive".into()),
        reply_tx,
    );
    app.enqueue_permission_request(request);
    assert!(app.active_permission_prompt().is_some());
    assert!(matches!(app.overlay(), Some(Overlay::Permission { .. })));

    app.open_palette();
    assert!(matches!(app.overlay(), Some(Overlay::Permission { .. })));
    assert!(app.active_permission_prompt().is_some());
    let notice = app
        .notices()
        .primary()
        .expect("blocked overlay should emit a warning notice");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert_eq!(
        notice.message,
        "Resolve the pending permission prompt first."
    );

    app.open_side_question("quick question");
    assert!(!app.has_side_question_overlay());
    assert!(matches!(app.overlay(), Some(Overlay::Permission { .. })));

    assert_eq!(app.handle_key(key('y')), None);
    assert!(app.overlay().is_none());
    assert!(app.active_permission_prompt().is_none());
    assert_eq!(rx.try_recv(), Ok(PermissionDecision::Allow));
}

#[test]
fn unconsumed_pending_steering_restores_into_composer_on_turn_end() {
    type FinishTurn = fn(&mut App);

    let attachment = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("shot.png".into()),
        source: AttachmentSource::Base64 {
            data: "AAAA".into(),
        },
    };

    let cases: [(&str, FinishTurn); 4] = [
        ("done", |app| {
            app.apply_agent_event(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: app.messages().to_vec(),
            });
        }),
        ("max_turns", |app| {
            app.apply_agent_event(AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 3,
                messages: app.messages().to_vec(),
            });
        }),
        ("error", |app| {
            app.apply_agent_event(AgentEvent::Error("boom".into()));
        }),
        ("interrupt", App::interrupt_active_turn),
    ];

    for (label, finish) in cases {
        let mut app = test_app();
        app.submit_user_message("working".into(), Vec::new());
        let (tx, _rx) = steering_channel();
        app.set_active_steering(Some(tx.clone()));
        tx.send(
            SteeringMessage::new("first queued", vec![attachment.clone()]),
            SteeringMode::Queue,
        )
        .expect("send first steering");
        tx.send(
            SteeringMessage::peer_mail("[Message from peer]: ignore me"),
            SteeringMode::Queue,
        )
        .expect("send peer mail");
        tx.send(
            SteeringMessage::text("[Message from user]: keep literal prefix"),
            SteeringMode::Queue,
        )
        .expect("send second steering");
        app.set_input("draft in composer".into());

        finish(&mut app);

        assert!(app.pending_steering().is_empty(), "{label}");
        assert_eq!(
            app.input(),
            "first queued [◫ Image #1: shot.png]\n[Message from user]: keep literal prefix\ndraft in composer",
            "{label}"
        );
        let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
            panic!("{label}: expected Submit action");
        };
        assert_eq!(
            content,
            vec![
                ContentBlock::Text {
                    text: "first queued ".into(),
                    citations: Vec::new(),
                },
                attachment.clone(),
                ContentBlock::Text {
                    text: "\n[Message from user]: keep literal prefix\ndraft in composer".into(),
                    citations: Vec::new(),
                },
            ],
            "{label}"
        );
    }
}

#[test]
fn session_context_snapshot_breaks_down_messages_and_metadata() {
    let mut app = test_app()
        .with_provider(TEST_PROVIDER)
        .with_session_id("session-9")
        .with_context_window(200_000)
        .with_messages(vec![
            Message::user("<compaction-summary>Prior summary text here.</compaction-summary>")
                .with_compaction(ox_core::compaction::CompactionMetadata {
                    summary: "Prior summary text here.".into(),
                    ..ox_core::compaction::CompactionMetadata::default()
                }),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::Text {
                        text: "0123456789ab".into(),
                        citations: Vec::new(),
                    },
                    ContentBlock::Attachment {
                        media_type: "image/png".into(),
                        filename: Some("shot.png".into()),
                        source: AttachmentSource::Base64 {
                            data: "AAAA".into(),
                        },
                    },
                ],
            ),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::Reasoning {
                        text: "01234567".into(),
                        signature: None,
                    },
                    ContentBlock::Text {
                        text: "0123456789abcdef".into(),
                        citations: Vec::new(),
                    },
                    ContentBlock::ToolCall {
                        id: "c1".into(),
                        name: LOAD_TOOL_SCHEMAS_NAME.into(),
                        arguments: serde_json::json!({ "names": ["mcp__a", "mcp__b"] }),
                        thought_signature: None,
                    },
                    ContentBlock::ToolCall {
                        id: "c2".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({ "command": "ls" }),
                        thought_signature: None,
                    },
                ],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::ToolResult {
                        call_id: "c1".into(),
                        content: "loaded".into(),
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        call_id: "c2".into(),
                        content: "x".repeat(400),
                        is_error: false,
                    },
                ],
            ),
        ]);
    app.set_context_metadata(ox_core::context::AgentContextMetadata {
        prompt_breakdown: ox_core::prompt::PromptTokenBreakdown {
            total_tokens: 500,
            instructions_tokens: 500,
            ..Default::default()
        },
        tool_schema_tokens: 1_500,
        tool_count: 12,
        deferred_tools_loaded: 2,
        auto_compact_threshold_pct: Some(85),
        compaction_threshold_tokens: None,
    });

    let snap = app.session_context_snapshot();
    assert_eq!(snap.model, TEST_MODEL);
    assert_eq!(snap.provider.as_deref(), Some(TEST_PROVIDER));
    assert_eq!(snap.session_id.as_deref(), Some("session-9"));
    assert_eq!(snap.context_window, Some(200_000));
    assert_eq!(snap.auto_compact_threshold_pct, Some(85));
    assert_eq!(snap.system_tokens, 500);
    assert_eq!(snap.tool_schema_tokens, 1_500);
    assert!(snap.compaction_summary_tokens > 0);
    assert_eq!(snap.user_tokens, 3);
    assert_eq!(snap.attachment_tokens, 256);
    assert_eq!(snap.reasoning_tokens, 2);
    assert!(snap.assistant_tokens >= 4);
    assert_eq!(snap.tool_output_tokens, 101);
    assert_eq!(snap.user_turns, 1);
    assert_eq!(snap.assistant_messages, 1);
    assert_eq!(snap.tool_count, 12);
    assert_eq!(snap.deferred_tools_loaded, 2);
    assert_eq!(snap.tool_result_count, 2);
    assert_eq!(snap.largest_tool_output, Some(("bash".into(), 100)));
}

#[test]
fn context_command_opens_context_breakdown_info_overlay() {
    let mut app = test_app()
        .with_context_window(100_000)
        .with_messages(vec![Message::user("hello")]);
    app.set_context_metadata(ox_core::context::AgentContextMetadata {
        prompt_breakdown: ox_core::prompt::PromptTokenBreakdown {
            instructions_tokens: 1_200,
            skills_tokens: 300,
            mcp_index_tokens: 500,
            total_tokens: 2_000,
        },
        ..Default::default()
    });

    app.set_input("/context".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    match app.overlay() {
        Some(Overlay::Info { title, body, .. }) => {
            assert_eq!(title, "Context Breakdown");
            assert!(body.contains(TEST_MODEL));
            assert!(body.contains("System prompt & AGENTS.md"));
            assert!(body.contains("Skills"));
            assert!(body.contains("Tool schemas & MCP index"));
        }
        other => panic!("expected Context Breakdown info overlay, got {other:?}"),
    }
}

#[tokio::test]
async fn with_plugins_emits_no_startup_warnings_and_enter_selects_highlighted_command() {
    let alpha = mock_plugin(
        "alpha",
        vec![
            plugin_cmd("deploy", "alpha deploy"),
            plugin_cmd("stats", "alpha stats"),
            plugin_cmd("help", "alpha help"),
        ],
    )
    .await;
    let beta = mock_plugin("beta", vec![plugin_cmd("deploy", "beta deploy")]).await;

    let mut app = test_app().with_plugins(vec![alpha, beta]);
    assert_eq!(app.entries(), []);

    type_text(&mut app, "/sta");
    assert!(app.active_trigger().is_some());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::InvokePluginCommand {
            plugin: "alpha".into(),
            command: "stats".into(),
            args: String::new(),
        })
    );
    assert!(app.active_trigger().is_none());

    type_text(&mut app, "/deploy");
    assert!(app.active_trigger().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::InvokePluginCommand {
            plugin: "beta".into(),
            command: "deploy".into(),
            args: String::new(),
        })
    );

    type_text(&mut app, "/stats 7d");
    assert!(app.active_trigger().is_none());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::InvokePluginCommand {
            plugin: "alpha".into(),
            command: "stats".into(),
            args: "7d".into(),
        })
    );

    type_text(&mut app, "/deploy prod");
    assert!(app.active_trigger().is_none());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Ambiguous command `/deploy`, matches: /alpha:deploy, /beta:deploy.".into()
        ))
    );
}

#[tokio::test]
async fn enter_in_slash_popup_prefers_exact_builtin_alias_and_exact_plugin_suffix() {
    let alpha = mock_plugin(
        "alpha",
        vec![
            plugin_cmd("stats-all", "alpha all stats"),
            plugin_cmd("exit", "alpha exit"),
        ],
    )
    .await;
    let beta = mock_plugin("beta", vec![plugin_cmd("stats", "beta stats")]).await;

    let mut app = test_app().with_plugins(vec![alpha, beta]);

    type_text(&mut app, "/stats");
    assert!(app.active_trigger().is_some());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::InvokePluginCommand {
            plugin: "beta".into(),
            command: "stats".into(),
            args: String::new(),
        })
    );

    type_text(&mut app, "/exit");
    assert!(app.active_trigger().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Quit));
}

#[test]
fn model_command_and_alt_m_open_select_overlay_filter_and_emit_switch_action() {
    let mut app = test_app()
        .with_model_resolver(test_model_resolver())
        .with_active_model_key("fast");

    app.set_input("/model plain".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchModel("plain".into()))
    );
    assert!(app.overlay().is_none());

    assert_eq!(app.handle_key(alt(KeyCode::Char('m'))), None);
    match app.overlay() {
        Some(Overlay::Select { title, list, .. }) => {
            assert_eq!(title, "Switch model");
            assert_eq!(list.items.len(), 2);
            assert_eq!(list.selected, 0);
            assert_eq!(list.items[0].label, "fast - Test Model (openai) (active)");
            assert_eq!(list.items[1].label, "plain - Test Model Alt (anthropic)");
        }
        other => panic!("expected Overlay::Select for model picker, got {other:?}"),
    }

    type_text(&mut app, "plain");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchModel("plain".into()))
    );
    assert!(app.overlay().is_none());

    let mut bare_app = test_app();
    bare_app.set_input("/model".into());
    assert_eq!(bare_app.handle_key(key(KeyCode::Enter)), None);
    assert!(bare_app.overlay().is_none());
    let bare_notice = bare_app
        .notices()
        .primary()
        .expect("missing resolver should surface NoticeBar warning");
    assert_eq!(bare_notice.severity, crate::notices::NoticeSeverity::Warn);
    assert_eq!(
        bare_notice.message,
        "Model switching is unavailable in this session"
    );
}

#[test]
fn effort_cycling_uses_extends_base_model_supported_efforts() {
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "bounded-base"
        provider_wire = "anthropic"
        context_window = 200000
        max_output_tokens = 32768
        supports_reasoning = true
        supported_efforts = ["low", "high"]
    "#})
    .unwrap();
    let models = BTreeMap::from([(
        "corp".to_owned(),
        ModelConfig {
            provider: "relay".to_owned(),
            model: "corp/custom-deployment".to_owned(),
            extends: Some("bounded-base".to_owned()),
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
        },
    )]);
    let parent_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: "corp/custom-deployment".to_owned(),
        provider: Some("anthropic".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(200_000),
        max_output_tokens: Some(32_768),
        reasoning_effort: Some(ReasoningEffort::Low),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    let resolver = Arc::new(
        ConfigModelResolver::new(
            parent_wire,
            Some("relay".to_owned()),
            default_target,
            BTreeMap::new(),
            models,
            BTreeMap::new(),
            catalog,
        )
        .with_default_model_key(Some("corp".to_owned())),
    );
    let mut app = App::new("corp/custom-deployment")
        .with_model_resolver(resolver)
        .with_active_model_key("corp")
        .with_reasoning_effort(ReasoningEffort::Low);

    assert_eq!(
        app.handle_key(alt(KeyCode::Char('t'))),
        Some(AppAction::SetReasoningEffort(ReasoningEffort::High))
    );
}

#[test]
fn effort_command_and_alt_t_open_select_overlay_cycle_and_warn_on_non_reasoning() {
    let resolver = test_model_resolver();
    let mut app = test_app()
        .with_model_resolver(Arc::clone(&resolver))
        .with_reasoning_effort(ReasoningEffort::Low);

    app.set_input("/effort high".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetReasoningEffort(ReasoningEffort::High))
    );

    app.set_input("/effort".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    match app.overlay() {
        Some(Overlay::Select { title, list, .. }) => {
            assert_eq!(title, "Reasoning effort");
            let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
            assert_eq!(labels, vec!["low (active)", "medium", "high"]);
            assert_eq!(list.selected, 0);
        }
        other => panic!("expected Overlay::Select for effort picker, got {other:?}"),
    }
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetReasoningEffort(ReasoningEffort::Medium))
    );

    app.set_reasoning_effort(Some(ReasoningEffort::Low));
    assert_eq!(
        app.handle_key(alt(KeyCode::Char('t'))),
        Some(AppAction::SetReasoningEffort(ReasoningEffort::Medium))
    );
    app.set_reasoning_effort(Some(ReasoningEffort::Medium));
    assert_eq!(
        app.handle_key(alt(KeyCode::Char('t'))),
        Some(AppAction::SetReasoningEffort(ReasoningEffort::High))
    );
    app.set_reasoning_effort(Some(ReasoningEffort::High));
    assert_eq!(
        app.handle_key(alt(KeyCode::Char('t'))),
        Some(AppAction::SetReasoningEffort(ReasoningEffort::Low))
    );

    let mut plain_app = App::new(TEST_MODEL_ALT).with_model_resolver(resolver);
    plain_app.set_input("/effort".into());
    assert_eq!(plain_app.handle_key(key(KeyCode::Enter)), None);
    assert!(plain_app.overlay().is_none());
    let notice = plain_app
        .notices()
        .primary()
        .expect("non-reasoning /effort should surface NoticeBar warning");
    assert_eq!(notice.severity, crate::notices::NoticeSeverity::Warn);
    assert!(notice.message.contains("does not support reasoning effort"));

    assert_eq!(plain_app.handle_key(alt(KeyCode::Char('t'))), None);
    let notice = plain_app
        .notices()
        .primary()
        .expect("non-reasoning Alt+T should surface NoticeBar warning");
    assert_eq!(notice.severity, crate::notices::NoticeSeverity::Warn);
    assert!(notice.message.contains("does not support reasoning effort"));
}

#[test]
fn mode_picker_and_shift_tab_hide_auto_without_permission_classifier() {
    let mut no_classifier = test_app();
    assert_eq!(no_classifier.session_mode(), SessionMode::Manual);
    assert_eq!(
        no_classifier.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Some(AppAction::SetSessionMode(SessionMode::Plan))
    );
    assert_eq!(
        no_classifier.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Some(AppAction::SetSessionMode(SessionMode::Yolo))
    );
    assert_eq!(
        no_classifier.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Some(AppAction::SetSessionMode(SessionMode::Manual))
    );

    no_classifier.set_input("/mode auto".into());
    assert_eq!(no_classifier.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(no_classifier.session_mode(), SessionMode::Manual);
    let warn_notice = no_classifier
        .notices()
        .get("session.mode")
        .expect("warning notice on /mode auto without classifier");
    assert!(
        warn_notice.message.contains("[auto_classifier]")
            && warn_notice.message.contains("PermissionRequest"),
        "{}",
        warn_notice.message
    );

    no_classifier.set_input("/mode".into());
    assert_eq!(no_classifier.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        no_classifier.overlay(),
        Some(Overlay::Select { list, .. })
            if list.items.len() == 3
                && !list.items.iter().any(|item| item.label.starts_with("Auto"))
    ));
}

#[test]
fn shift_tab_and_mode_command_manage_session_mode_and_policy_picker() {
    let builder_app = test_app().with_session_mode(SessionMode::Plan);
    assert_eq!(builder_app.session_mode(), SessionMode::Plan);
    assert!(builder_app.notices().is_empty());

    let mut app = test_app()
        .with_permission_classifier(true)
        .with_session_mode(SessionMode::Auto);
    assert_eq!(app.session_mode(), SessionMode::Auto);

    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Some(AppAction::SetSessionMode(SessionMode::Plan))
    );
    assert_eq!(app.session_mode(), SessionMode::Plan);

    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)),
        Some(AppAction::SetSessionMode(SessionMode::Manual))
    );
    assert_eq!(app.session_mode(), SessionMode::Manual);

    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)),
        Some(AppAction::SetSessionMode(SessionMode::Yolo))
    );
    assert_eq!(app.session_mode(), SessionMode::Yolo);
    assert!(app.notices().get("session.mode.yolo").is_some());

    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Some(AppAction::SetSessionMode(SessionMode::Auto))
    );
    assert_eq!(app.session_mode(), SessionMode::Auto);
    assert!(app.notices().get("session.mode.yolo").is_none());

    app.set_input("/mode plan".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetSessionMode(SessionMode::Plan))
    );
    assert_eq!(app.session_mode(), SessionMode::Plan);

    app.set_input("/mode invalid".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("unknown session mode")
    ));

    app.set_input("/mode".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select {
            title,
            list,
            details,
            ..
        })
            if title == "Session Mode (current: Plan)"
                && list.selected == 1
                && list.items.len() == 4
                && details == &vec![
                    "Auto: permission classifier active".to_owned(),
                    "Run /doctor to inspect active hooks and guard rules.".to_owned(),
                ]
    ));

    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetSessionMode(SessionMode::Manual))
    );
    assert_eq!(app.session_mode(), SessionMode::Manual);

    app.set_session_mode(SessionMode::Plan);
    let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        EXIT_PLAN_MODE_TOOL_NAME,
        serde_json::json!({ "summary": "Implement SessionMode" }),
        None,
        reply_tx,
    ));
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Confirm {
            title,
            message,
            confirm_label,
            cancel_label,
            selected: false,
            ..
        }) if title == "Exit Plan Mode"
            && message.contains("Implement SessionMode")
            && confirm_label == "[y] Exit Plan"
            && cancel_label == "[n] Stay in Plan"
    ));
    assert_eq!(app.handle_key(key(KeyCode::Char('y'))), None);
    assert_eq!(reply_rx.try_recv().ok(), Some(PermissionDecision::Allow));

    app.apply_agent_event(AgentEvent::SessionModeChanged(SessionMode::Auto));
    assert_eq!(app.session_mode(), SessionMode::Auto);
}

#[test]
fn exit_plan_mode_prompt_honors_target_mode_reason_and_fallback() {
    let cases = [
        (
            "manual target mode reason",
            Some("Exit Plan mode and switch to Manual mode to enable mutating tools?"),
            "Exit Plan mode and switch to Manual mode to enable mutating tools?\n\nPlan summary: Add diagnostics module",
        ),
        (
            "auto target mode reason",
            Some("Exit Plan mode and switch to Auto mode to enable mutating tools?"),
            "Exit Plan mode and switch to Auto mode to enable mutating tools?\n\nPlan summary: Add diagnostics module",
        ),
        (
            "missing reason falls back neutrally",
            None,
            "Exit Plan mode and enable mutating tools?\n\nPlan summary: Add diagnostics module",
        ),
    ];

    for (label, reason, expected) in cases {
        let mut app = test_app();
        app.set_session_mode(SessionMode::Plan);
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();

        app.enqueue_permission_request(PendingPermissionRequest::new(
            EXIT_PLAN_MODE_TOOL_NAME,
            serde_json::json!({ "summary": "Add diagnostics module" }),
            reason.map(str::to_owned),
            reply_tx,
        ));

        let Some(Overlay::Confirm { title, message, .. }) = app.overlay() else {
            panic!("{label}: expected exit plan mode confirm overlay");
        };
        assert_eq!(title, "Exit Plan Mode", "{label}");
        assert_eq!(message, expected, "{label}");
    }
}

#[test]
fn session_mode_switches_emit_session_only_notices() {
    let mut app = test_app();

    app.set_session_mode(SessionMode::Plan);
    let mode_notice = app
        .notices()
        .get("session.mode")
        .expect("session mode notice");
    assert!(
        mode_notice.message.contains("Session mode: Plan")
            && mode_notice.message.contains("(session only)"),
        "{}",
        mode_notice.message
    );

    app.set_session_mode(SessionMode::Yolo);
    let yolo_notice = app
        .notices()
        .get("session.mode.yolo")
        .expect("yolo mode notice");
    assert!(
        yolo_notice.message.contains("(session only)"),
        "{}",
        yolo_notice.message
    );
}

#[test]
fn mode_picker_snapshots_candidates_and_avoids_transcript_double_notice() {
    let mut app = test_app().with_session_mode(SessionMode::Manual);

    app.open_mode_picker();
    app.set_permission_classifier(true);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetSessionMode(SessionMode::Yolo))
    );
    assert_eq!(app.session_mode(), SessionMode::Yolo);
    assert_eq!(app.entries(), []);
    assert!(app.notices().get("session.mode.yolo").is_some());

    app.set_input("/mode plan".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetSessionMode(SessionMode::Plan))
    );
    assert_eq!(app.session_mode(), SessionMode::Plan);
    assert_eq!(app.entries(), []);
    assert!(app.notices().get("session.mode").is_some());

    app.open_mode_picker();
    app.set_permission_classifier(false);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.session_mode(), SessionMode::Plan);
}

#[tokio::test]
async fn mode_picker_reports_actionable_auto_diagnostics_and_doctor_pointer() {
    let picker_details = |app: &mut App| -> Vec<String> {
        app.open_mode_picker();
        let Some(Overlay::Select { details, .. }) = app.overlay() else {
            panic!("expected mode picker overlay");
        };
        details.clone()
    };

    let mut no_classifier = test_app();
    assert_eq!(
        picker_details(&mut no_classifier),
        [
            "Auto unavailable: no permission classifier active (enable [guard.auto_classifier] or a classifier plugin)",
            "Run /doctor to inspect active hooks and guard rules.",
        ]
    );

    let mut loading = test_app();
    loading.begin_plugin_load(PluginLoadKind::Startup);
    assert_eq!(
        picker_details(&mut loading),
        [
            "Auto: checking permission classifiers (plugins loading...)",
            "Run /doctor to inspect active hooks and guard rules.",
        ]
    );

    let mut config = TuiConfig::default();
    config.input.triggers.command = ':';
    let mut failed_guard = test_app().with_tui_config(config);
    failed_guard.mark_plugin_unavailable_with_reason(
        "guard".to_owned(),
        "invalid guard.toml\nline 4: syntax error",
    );
    assert_eq!(
        picker_details(&mut failed_guard),
        [
            "Auto unavailable: guard failed (invalid guard.toml). Run :plugin reload or :doctor.",
            "Run :doctor to inspect active hooks and guard rules.",
        ]
    );

    let guard_client = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            capabilities: PluginCapabilities {
                permission_classifier: true,
                ..PluginCapabilities::default()
            },
            ..PluginManifest::new("ox-plugin-guard", "0.3.0")
        })
        .connect()
        .await
        .expect("connect guard plugin"),
    );
    let mut active_plugin = test_app()
        .with_plugins(vec![guard_client])
        .with_permission_classifier(true);
    assert_eq!(
        picker_details(&mut active_plugin),
        [
            "Auto: ready via ox-plugin-guard",
            "Run /doctor to inspect active hooks and guard rules.",
        ]
    );

    let degraded_client = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            capabilities: PluginCapabilities {
                permission_classifier: true,
                ..PluginCapabilities::default()
            },
            services: vec![PluginServiceStatus {
                name: "classifier".to_owned(),
                state: PluginServiceState::Degraded,
                summary: Some("circuit breaker open".to_owned()),
                error: None,
            }],
            ..PluginManifest::new("ox-plugin-guard", "0.3.0")
        })
        .connect()
        .await
        .expect("connect degraded guard plugin"),
    );
    let mut degraded = test_app()
        .with_plugins(vec![degraded_client])
        .with_permission_classifier(true);
    assert_eq!(
        picker_details(&mut degraded),
        [
            "Auto: degraded (ox-plugin-guard: circuit breaker open).",
            "Run /doctor to inspect active hooks and guard rules.",
        ]
    );
}

#[tokio::test]
async fn mode_picker_ignores_permission_request_plugin_without_classifier_capability() {
    let perm_hook_only_client = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            capabilities: PluginCapabilities {
                permission_classifier: false,
                ..PluginCapabilities::default()
            },
            hooks: vec![ox_protocol::plugin::PluginHookSubscription {
                event: ox_core::hooks::HookEvent::PermissionRequest,
                matchers: vec!["bash".to_owned()],
                on_error: ox_core::hooks::HookErrorPolicy::Allow,
                stage: None,
            }],
            ..PluginManifest::new("rule-hook-plugin", "0.3.0")
        })
        .connect()
        .await
        .expect("connect non-classifier permission hook plugin"),
    );
    let mut app = test_app()
        .with_plugins(vec![perm_hook_only_client])
        .with_permission_classifier(false);
    app.open_mode_picker();
    let Some(Overlay::Select { details, .. }) = app.overlay() else {
        panic!("expected mode select overlay");
    };
    assert_eq!(
        details.as_slice(),
        [
            "Auto unavailable: no permission classifier active (enable [guard.auto_classifier] or a classifier plugin)",
            "Run /doctor to inspect active hooks and guard rules.",
        ]
    );
}

#[test]
fn mouse_command_emits_action_without_mutating_state_and_resyncs_idempotently() {
    let mut app = test_app();
    assert!(app.mouse_capture());

    for (cmd, expected) in [
        ("/mouse", Some(AppAction::SetMouseCapture(false))),
        ("/mouse toggle", Some(AppAction::SetMouseCapture(false))),
        ("/mouse on", Some(AppAction::SetMouseCapture(true))),
        ("/mouse off", Some(AppAction::SetMouseCapture(false))),
    ] {
        app.set_input(cmd.into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), expected, "{cmd}");
        assert!(
            app.mouse_capture(),
            "{cmd} must not mutate mouse_capture before runner confirmation"
        );
    }

    app.set_mouse_capture(false);
    assert!(!app.mouse_capture());

    for (cmd, expected) in [
        ("/mouse", Some(AppAction::SetMouseCapture(true))),
        ("/mouse toggle", Some(AppAction::SetMouseCapture(true))),
        ("/mouse off", Some(AppAction::SetMouseCapture(false))),
        ("/mouse on", Some(AppAction::SetMouseCapture(true))),
    ] {
        app.set_input(cmd.into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), expected, "{cmd}");
        assert!(
            !app.mouse_capture(),
            "{cmd} must not mutate mouse_capture before runner confirmation"
        );
    }

    app.set_input("/mouse bogus".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("usage: /mouse [on | off | toggle]")
    ));

    app.set_mouse_capture(true);
    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    app.set_input("/mouse off".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetMouseCapture(false))
    );
}

#[test]
fn toggle_mouse_capture_works_globally_via_keybinding_and_via_palette() {
    let mut app = test_app().with_messages(vec![Message::user("hi"), Message::assistant("hello")]);
    app.keymap_mut()
        .bind(KeyChord::alt('x'), CommandId::ToggleMouseCapture);
    app.keymap_mut().bind(
        "Ctrl+X m"
            .parse::<KeySequence>()
            .expect("parse multi-chord sequence"),
        CommandId::ToggleMouseCapture,
    );

    let t0 = Instant::now();
    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert!(app.quit_confirm_hint().is_some());
    assert_eq!(
        app.handle_key_at(alt('x'), t0 + Duration::from_millis(50)),
        Some(AppAction::SetMouseCapture(false))
    );
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(app.mouse_capture());

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert_eq!(
        app.handle_key_at(alt('x'), t0 + Duration::from_millis(25)),
        Some(AppAction::SetMouseCapture(false))
    );
    assert_eq!(
        app.handle_key_at(key('m'), t0 + Duration::from_millis(50)),
        None,
        "global toggle keybinding must clear any pending chord prefix"
    );
    assert_eq!(app.input(), "m");
    app.set_input(String::new());

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert_eq!(
        app.handle_key_at(key('m'), t0 + Duration::from_millis(50)),
        Some(AppAction::SetMouseCapture(false))
    );

    app.open_palette();
    assert!(app.overlay().is_some());
    assert_eq!(
        app.handle_key(alt('x')),
        Some(AppAction::SetMouseCapture(false))
    );
    assert!(
        app.overlay().is_some(),
        "global toggle keybinding should not dismiss an open overlay"
    );

    type_text(&mut app, "toggle-mouse-capture");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetMouseCapture(false))
    );
    assert!(app.overlay().is_none());

    app.set_mouse_capture(false);
    app.open_palette();
    type_text(&mut app, "toggle-mouse-capture");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetMouseCapture(true))
    );

    app.set_input("/rewind".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));
    assert_eq!(
        app.handle_key(alt('x')),
        Some(AppAction::SetMouseCapture(true))
    );
    assert!(
        matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))),
        "global toggle keybinding should not close fullscreen mode"
    );

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    app.set_mouse_capture(true);
    app.submit_user_message("busy turn".into(), Vec::new());
    assert!(app.is_busy());
    assert_eq!(
        app.handle_key(alt('x')),
        Some(AppAction::SetMouseCapture(false))
    );
}

#[test]
fn toggle_mouse_capture_preserves_multi_chord_sequences_when_bound_to_second_chord() {
    let mut app = test_app();
    app.keymap_mut()
        .bind(KeyChord::ctrl('e'), CommandId::ToggleMouseCapture);
    app.keymap_mut()
        .bind(KeyChord::ctrl('d'), CommandId::ToggleMouseCapture);
    app.keymap_mut()
        .bind(KeyChord::alt('x'), CommandId::ToggleMouseCapture);
    let t0 = Instant::now();

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert_eq!(
        app.handle_key_at(ctrl('e'), t0 + Duration::from_millis(50)),
        Some(AppAction::OpenEditor)
    );
    assert!(app.mouse_capture());

    assert!(!app.is_diff_pane_open());
    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert!(matches!(
        app.handle_key_at(ctrl('d'), t0 + Duration::from_millis(50)),
        Some(AppAction::RefreshDiff { .. })
    ));
    assert!(app.is_diff_pane_open());
    assert!(app.mouse_capture());

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert_eq!(
        app.handle_key_at(ctrl('d'), t0 + Duration::from_millis(50)),
        None
    );
    assert!(!app.is_diff_pane_open());
    assert!(app.mouse_capture());

    assert_eq!(
        app.handle_key_at(ctrl('e'), t0),
        Some(AppAction::SetMouseCapture(false))
    );
    assert_eq!(
        app.handle_key_at(ctrl('d'), t0),
        Some(AppAction::SetMouseCapture(false))
    );

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert_eq!(
        app.handle_key_at(alt('x'), t0 + Duration::from_millis(50)),
        Some(AppAction::SetMouseCapture(false))
    );
    assert_eq!(
        app.handle_key_at(ctrl('e'), t0 + Duration::from_millis(75)),
        Some(AppAction::SetMouseCapture(false)),
        "unbound second chord should clear pending prefix after toggling mouse capture"
    );
}

#[test]
fn toggle_mouse_capture_ignores_stale_pending_chord_when_focus_leaves_chord_surface() {
    let mut app = test_app();
    app.keymap_mut()
        .bind(KeyChord::ctrl('e'), CommandId::ToggleMouseCapture);
    let t0 = Instant::now();

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    app.open_palette();
    assert!(app.overlay().is_some());

    assert_eq!(
        app.handle_key_at(ctrl('e'), t0 + Duration::from_millis(50)),
        Some(AppAction::SetMouseCapture(false)),
        "stale pending chord must not block global ToggleMouseCapture once focus moves to an overlay"
    );
    assert!(
        app.overlay().is_some(),
        "global ToggleMouseCapture should leave the overlay open"
    );

    assert_eq!(
        app.handle_key_at(key(KeyCode::Esc), t0 + Duration::from_millis(60)),
        None
    );
    assert!(app.overlay().is_none());

    assert_eq!(
        app.handle_key_at(ctrl('x'), t0 + Duration::from_millis(100)),
        None
    );
    _ = app.handle_mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(120),
    );
    assert_eq!(
        app.handle_key_at(ctrl('e'), t0 + Duration::from_millis(140)),
        Some(AppAction::SetMouseCapture(false)),
        "mouse interaction must clear a pending chord prefix before ToggleMouseCapture"
    );
}

#[test]
fn set_mouse_capture_false_clears_last_click_and_ignores_mouse_events() {
    let mut app =
        test_app().with_messages(vec![Message::user("first"), Message::assistant("reply")]);
    app.set_input("/rewind".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));

    let mut hit_map = HitMap::default();
    hit_map.push(
        ratatui::layout::Rect::new(0, 0, 20, 1),
        HitTarget::RewindTurn(0),
    );
    app.set_hit_map(hit_map);

    let t0 = Instant::now();
    let click_down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    let click_up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: 2,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };

    assert_eq!(app.handle_mouse_at(click_down, t0), None);
    assert_eq!(app.handle_mouse_at(click_up, t0), None);

    app.set_mouse_capture(false);
    assert_eq!(
        app.handle_mouse_at(click_down, t0 + Duration::from_millis(50)),
        None
    );
    assert_eq!(
        app.handle_mouse_at(click_up, t0 + Duration::from_millis(50)),
        None
    );

    app.set_mouse_capture(true);
    assert_eq!(
        app.handle_mouse_at(click_down, t0 + Duration::from_millis(100)),
        None,
    );
    assert_eq!(
        app.handle_mouse_at(click_up, t0 + Duration::from_millis(100)),
        None,
        "disabling mouse capture must clear last_click so re-enabling does not trigger a stale double-click"
    );
    assert_eq!(
        app.handle_mouse_at(click_down, t0 + Duration::from_millis(150)),
        None
    );
    assert_eq!(
        app.handle_mouse_at(click_up, t0 + Duration::from_millis(150)),
        Some(AppAction::Rewind {
            turn_index: 0,
            prefill: true,
        })
    );

    app.set_hit_map(HitMap::default());
    app.set_mouse_capture(true);
    let shift_scroll = MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::SHIFT,
    };
    assert_eq!(app.handle_mouse_at(shift_scroll, t0), None);
    assert_eq!(app.scroll(), 0);

    let plain_scroll = MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(app.handle_mouse_at(plain_scroll, t0), None);
    assert_eq!(app.scroll(), 3);
}

#[test]
fn theme_preview_cancel_and_commit_preserve_runtime_mouse_capture() {
    let mut app = test_app().with_tui_layers(None, toml::Table::new());
    let original_theme = app.active_theme_name().to_owned();
    assert!(app.mouse_capture());

    app.set_input("/theme".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);

    app.set_mouse_capture(false);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.active_theme_name(), original_theme);
    assert!(!app.mouse_capture());

    app.set_input("/theme".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert!(
        !app.mouse_capture(),
        "live theme preview must preserve runtime mouse_capture = false"
    );

    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert_ne!(app.active_theme_name(), original_theme);
    assert!(
        !app.mouse_capture(),
        "committing a /theme switch must preserve runtime mouse_capture = false"
    );

    app.set_input("/theme".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);

    app.set_mouse_capture(true);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.mouse_capture());
}

fn test_model_resolver() -> Arc<ConfigModelResolver> {
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "test-model"
        name = "Test Model"
        provider_wire = "openai"
        context_window = 128000
        max_output_tokens = 16384
        supports_reasoning = true
        supported_efforts = ["low", "medium", "high"]

        [[models]]
        id = "test-model-alt"
        name = "Test Model Alt"
        provider_wire = "anthropic"
        context_window = 200000
        max_output_tokens = 32768
        supports_reasoning = false
    "#})
    .expect("parse test catalog");

    let provider = |wire| ProviderConfig {
        wire,
        base_url: Some("http://127.0.0.1:9".to_owned()),
        api_key: Some("test-key".to_owned()),
        api_key_file: None,
        auth_plugin: None,
        auth_account: None,
        auth_command: None,
        extra_headers: BTreeMap::new(),
        wire_hints: ox_core::config::ProviderWireHints::default(),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        proxy_url: None,
        proxy_url_file: None,
        timeout_ms: None,
        max_retries: None,
        retry_base_delay_ms: None,
    };
    let mut providers = BTreeMap::new();
    providers.insert("openai".to_owned(), provider(ProviderWire::OpenAi));
    providers.insert("anthropic".to_owned(), provider(ProviderWire::Anthropic));

    let mut models = BTreeMap::new();
    models.insert(
        "fast".to_owned(),
        ModelConfig {
            provider: "openai".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
        },
    );
    models.insert(
        "plain".to_owned(),
        ModelConfig {
            provider: "anthropic".to_owned(),
            model: TEST_MODEL_ALT.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
        },
    );

    let parent_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: Some("Test Model".to_owned()),
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };

    Arc::new(ConfigModelResolver::new(
        parent_wire,
        Some("openai".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        catalog,
    ))
}

#[test]
fn user_steering_recall_hides_peer_mail_and_preserves_display_content() {
    let mut app = test_app();
    let messages = app.submit_user_blocks_with_display(
        vec![ContentBlock::Text {
            text: "expanded prompt".into(),
            citations: Vec::new(),
        }],
        vec!["skill:review".into()],
        Some(vec![ContentBlock::Text {
            text: "please $review this".into(),
            citations: Vec::new(),
        }]),
    );
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].context_tags, vec!["skill:review"]);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::User("please $review this".into())]
    );

    let (tx, mut rx) = steering_channel();
    app.set_active_steering(Some(tx.clone()));
    let message =
        SteeringMessage::text("also $review that").with_context_tags(vec!["skill:review".into()]);
    assert_eq!(message.context_tags, vec!["skill:review"]);
    assert_eq!(message.to_message().context_tags, vec!["skill:review"]);
    tx.send(message, SteeringMode::Queue)
        .expect("queue user steering");
    tx.send(
        SteeringMessage::peer_mail("[Message from worker]: done"),
        SteeringMode::Queue,
    )
    .expect("queue peer mail");

    let pending = app.pending_steering();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].display_content(),
        &[ContentBlock::Text {
            text: "also $review that".into(),
            citations: Vec::new(),
        }]
    );

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "also $review that");
    assert_eq!(app.pending_steering(), Vec::new());
    let remaining = rx.try_recv().expect("peer mail preserved in queue");
    assert_eq!(
        remaining.0,
        SteeringMessage::peer_mail("[Message from worker]: done")
    );

    app.apply_agent_event(AgentEvent::Done {
        messages: app.messages().to_vec(),
        reason: AgentStopReason::Completed(ox_core::client::StopReason::EndTurn),
        turns: 1,
    });
    assert_eq!(
        app.apply_rewind(0, true).as_deref(),
        Some("please $review this")
    );
    assert_eq!(app.input(), "please $review this");
}

#[test]
fn login_command_dispatches_respects_read_only_guard_and_cancels_on_esc() {
    let mut app = test_app();
    type_text(&mut app, "/login openai-sub --device");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::AuthLogin {
            provider: Some("openai-sub".to_owned()),
            device: true,
            no_browser: false,
        })
    );

    app.begin_auth_login("auth-openai".to_owned());
    app.apply_plugin_notice_event(&ox_core::plugin::PluginNoticeEvent {
        plugin_name: "auth-openai".to_owned(),
        params: ox_core::plugin::HostNoticeParams {
            key: ox_core::plugin::AUTH_CHALLENGE_NOTICE_KEY.to_owned(),
            message: Some("Open https://auth.example.test/device".to_owned()),
            started_at_ms: None,
            severity: ox_core::plugin::PluginNoticeSeverity::Accent,
            session_id: None,
        },
    });
    assert!(app.is_auth_logging_in());
    type_text(&mut app, "/login");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let dup_notice = app
        .notices()
        .get(crate::app::AUTH_LOGIN_NOTICE_KEY)
        .expect("duplicate login warning notice");
    assert_eq!(dup_notice.severity, NoticeSeverity::Warn);
    assert!(dup_notice.message.contains("already in progress"));

    assert_eq!(
        app.handle_key(key(KeyCode::Esc)),
        Some(AppAction::CancelAuthLogin)
    );
    app.finish_auth_login();
    assert!(!app.is_auth_logging_in());
    assert!(
        app.notices()
            .get(crate::app::AUTH_LOGIN_NOTICE_KEY)
            .is_none()
    );
    assert!(
        app.notices()
            .get("plugin.notice.auth-openai.auth.challenge")
            .is_none()
    );

    let mut ro_app = test_app().with_read_only(true);
    type_text(&mut ro_app, "/login");
    assert_eq!(ro_app.handle_key(key(KeyCode::Enter)), None);
    let notice = ro_app
        .notices()
        .get(crate::app::BUSY_COMMAND_NOTICE_KEY)
        .expect("read-only warning notice");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert!(notice.message.contains("read-only"));
}

#[test]
fn daemon_model_picker_opens_from_advertised_options_or_warns_when_empty() {
    let mut app = test_app().with_daemon_mode(true);
    app.set_daemon_model("alt".to_owned(), None);
    app.set_daemon_model_options(vec![
        DaemonModelOption {
            value: "primary".to_owned(),
            name: "primary".to_owned(),
            description: Some("Primary model".to_owned()),
            display_name: None,
        },
        DaemonModelOption {
            value: "alt".to_owned(),
            name: "alt".to_owned(),
            description: Some("Alt model".to_owned()),
            display_name: None,
        },
    ]);

    type_text(&mut app, "/model");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(Overlay::Select { title, list, .. }) = app.overlay() else {
        panic!("expected daemon model picker overlay");
    };
    assert_eq!(title, "Switch model");
    assert_eq!(list.selected, 1);
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        vec!["primary - Primary model", "alt - Alt model (active)",]
    );

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchModel("primary".to_owned()))
    );

    let mut empty_app = test_app().with_daemon_mode(true);
    type_text(&mut empty_app, "/model");
    assert_eq!(empty_app.handle_key(key(KeyCode::Enter)), None);
    assert!(empty_app.overlay().is_none());
    let warn = empty_app
        .notices()
        .get(crate::app::MODEL_SWITCH_NOTICE_KEY)
        .expect("empty daemon model options warning");
    assert_eq!(warn.severity, NoticeSeverity::Warn);
    assert!(
        warn.message.contains("No models advertised by daemon"),
        "unexpected warning message: {}",
        warn.message
    );
}

#[test]
fn daemon_model_picker_falls_back_to_display_name_and_deduplicates_name() {
    let mut app = test_app().with_daemon_mode(true);
    app.set_daemon_model("exact".to_owned(), None);
    app.set_daemon_model_options(vec![
        DaemonModelOption {
            value: "trimmed".to_owned(),
            name: "trimmed".to_owned(),
            description: Some("  Primary (openai)  ".to_owned()),
            display_name: Some("Ignored Fallback".to_owned()),
        },
        DaemonModelOption {
            value: "fallback".to_owned(),
            name: "provider/slug".to_owned(),
            description: Some("   ".to_owned()),
            display_name: Some("  Friendly Name  ".to_owned()),
        },
        DaemonModelOption {
            value: "same-desc".to_owned(),
            name: "same-desc".to_owned(),
            description: Some("same-desc".to_owned()),
            display_name: Some("Display Fallback".to_owned()),
        },
        DaemonModelOption {
            value: "blank-display".to_owned(),
            name: "blank-display".to_owned(),
            description: None,
            display_name: Some("   ".to_owned()),
        },
        DaemonModelOption {
            value: "exact".to_owned(),
            name: "exact".to_owned(),
            description: None,
            display_name: Some("exact".to_owned()),
        },
    ]);

    type_text(&mut app, "/model");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(Overlay::Select { list, .. }) = app.overlay() else {
        panic!("expected daemon model picker overlay");
    };
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "trimmed - Primary (openai)",
            "provider/slug - Friendly Name",
            "same-desc - Display Fallback",
            "blank-display",
            "exact (active)",
        ]
    );
}

#[test]
fn local_model_picker_resolves_catalog_display_names_and_deduplicates_provider() {
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "test-model"
        name = "Test Model"
        provider_wire = "openai"
        context_window = 128000
        max_output_tokens = 16384
        supports_reasoning = false

        [[models]]
        id = "test-model-alt"
        name = "Test Model Alt"
        provider_wire = "anthropic"
        context_window = 200000
        max_output_tokens = 32768
        supports_reasoning = false
    "#})
    .expect("parse catalog");

    let model = |provider: &str, wire_model: &str| ModelConfig {
        provider: provider.to_owned(),
        model: wire_model.to_owned(),
        extends: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        pricing: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
    };
    let models = BTreeMap::from([
        ("Test Model".to_owned(), model("openai", TEST_MODEL)),
        ("alias".to_owned(), model("openai", TEST_MODEL)),
        ("openai".to_owned(), model("openai", "openai")),
        ("openai/custom".to_owned(), model("openai", "raw-wire")),
        ("openai/fast".to_owned(), model("openai", TEST_MODEL)),
        ("openai:alt".to_owned(), model("openai", TEST_MODEL_ALT)),
        (
            "openai/raw-wire".to_owned(),
            model("openai", "openai/raw-wire"),
        ),
        ("openai-extra/fast".to_owned(), model("openai", TEST_MODEL)),
    ]);

    let parent_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: Some("Test Model".to_owned()),
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    let resolver = Arc::new(ConfigModelResolver::new(
        parent_wire,
        Some("openai".to_owned()),
        default_target,
        BTreeMap::new(),
        models,
        BTreeMap::new(),
        catalog,
    ));

    let mut app = test_app()
        .with_model_resolver(resolver)
        .with_active_model_key("openai/fast");
    app.set_input("/model".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    let Some(Overlay::Select { list, .. }) = app.overlay() else {
        panic!("expected local model picker overlay");
    };
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "Test Model - openai",
            "alias - Test Model (openai)",
            "openai",
            "openai-extra/fast - Test Model (openai)",
            "openai/custom - raw-wire",
            "openai/fast - Test Model (active)",
            "openai/raw-wire",
            "openai:alt - Test Model Alt",
        ]
    );
}

#[test]
fn concurrency_command_shows_value_sets_action_and_respects_read_only() {
    let mut app = test_app().with_max_parallel_tool_calls(Some(4));
    app.set_input("/concurrency".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Parallel tool concurrency: 4".into()
        ))
    );

    app.set_input("/concurrency unlimited".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetMaxParallelToolCalls(None))
    );

    app.set_input("/concurrency 8".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetMaxParallelToolCalls(Some(8)))
    );

    let mut ro = test_app()
        .with_read_only(true)
        .with_max_parallel_tool_calls(None);
    ro.set_input("/concurrency".into());
    assert_eq!(ro.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        ro.entries().last(),
        Some(&TranscriptEntry::System(
            "Parallel tool concurrency: unlimited".into()
        ))
    );

    ro.set_input("/concurrency 2".into());
    assert_eq!(ro.handle_key(key(KeyCode::Enter)), None);
    assert!(
        ro.notices()
            .get(crate::app::BUSY_COMMAND_NOTICE_KEY)
            .is_some_and(|n| n.message.contains("read-only"))
    );
}

#[test]
fn concurrency_arg_trigger_tab_completes_and_enter_submits() {
    let mut app = test_app();
    type_text(&mut app, "/concurrency u");
    assert!(
        app.active_trigger()
            .is_some_and(|t| t.candidates[0].label == "unlimited")
    );
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "/concurrency unlimited ");
    assert!(app.active_trigger().is_none());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetMaxParallelToolCalls(None))
    );

    type_text(&mut app, "/concurrency 4");
    assert!(
        app.active_trigger()
            .is_some_and(|t| t.candidates[0].label == "4")
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SetMaxParallelToolCalls(Some(4)))
    );
    assert!(app.active_trigger().is_none());
}

#[tokio::test]
async fn palette_prefills_optional_then_required_args_and_runs_optional_only_in_standalone_mode() {
    let plugin = mock_plugin(
        "deploy",
        vec![
            PluginCommand {
                name: "release".to_owned(),
                description: "Deploy target".to_owned(),
                default_keybinding: None,
                arguments: vec![
                    PluginCommandArg {
                        name: "flag".to_owned(),
                        description: None,
                        required: false,
                    },
                    PluginCommandArg {
                        name: "target".to_owned(),
                        description: None,
                        required: true,
                    },
                ],
                inline_trigger: None,
            },
            PluginCommand {
                name: "status".to_owned(),
                description: "Show status".to_owned(),
                default_keybinding: None,
                arguments: vec![PluginCommandArg {
                    name: "flag".to_owned(),
                    description: None,
                    required: false,
                }],
                inline_trigger: None,
            },
        ],
    )
    .await;

    let mut app = test_app().with_plugins(vec![plugin]);
    assert_deploy_palette_prefill_and_run(&mut app);
}

#[test]
fn palette_prefills_optional_then_required_args_and_runs_optional_only_in_daemon_mode() {
    let mut app = test_app().with_daemon_mode(true);
    app.set_daemon_commands(vec![
        DaemonCommandSpec {
            name: "deploy:release".to_owned(),
            description: "Deploy target".to_owned(),
            usage: Some("[flag] <target>".to_owned()),
            requires_args: true,
            plugin_target: Some(PluginCommandTarget {
                plugin: "deploy".to_owned(),
                command: "release".to_owned(),
            }),
            inline_trigger: None,
        },
        DaemonCommandSpec {
            name: "deploy:status".to_owned(),
            description: "Show status".to_owned(),
            usage: Some("[flag]".to_owned()),
            requires_args: false,
            plugin_target: Some(PluginCommandTarget {
                plugin: "deploy".to_owned(),
                command: "status".to_owned(),
            }),
            inline_trigger: None,
        },
    ]);
    assert_deploy_palette_prefill_and_run(&mut app);
}

fn assert_deploy_palette_prefill_and_run(app: &mut App) {
    app.open_palette();
    type_text(app, "/deploy:release");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "/deploy:release ");

    app.set_input(String::new());
    app.open_palette();
    type_text(app, "/deploy:status");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::InvokePluginCommand {
            plugin: "deploy".to_owned(),
            command: "status".to_owned(),
            args: String::new(),
        })
    );
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "");
}

#[test]
fn profile_command_opens_picker_handles_none_and_rejects_while_busy() {
    let parent_wire: Arc<dyn ox_core::client::Wire> = Arc::new(ScriptedWire::from_turns([]));
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    let profiles = BTreeMap::from([
        (
            "coding".to_owned(),
            ox_core::config::AgentProfile {
                description: Some("Coding workflow".to_owned()),
                ..ox_core::config::AgentProfile::default()
            },
        ),
        (
            "writing".to_owned(),
            ox_core::config::AgentProfile {
                description: Some("Writing workflow".to_owned()),
                ..ox_core::config::AgentProfile::default()
            },
        ),
    ]);
    let resolver = Arc::new(ConfigModelResolver::new(
        parent_wire,
        Some("openai".to_owned()),
        default_target,
        BTreeMap::new(),
        BTreeMap::new(),
        profiles,
        ModelCatalog::default(),
    ));

    let mut app = test_app()
        .with_model_resolver(resolver)
        .with_active_profile("coding");

    app.set_input("/profile".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(Overlay::Select { list, .. }) = app.overlay() else {
        panic!("expected profile picker overlay");
    };
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "none - base config",
            "coding - Coding workflow (active)",
            "writing - Writing workflow",
        ]
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchProfile(Some("coding".to_owned())))
    );

    // Selecting `none - base config` from picker emits `SwitchProfile(None)`.
    app.set_input("/profile".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchProfile(None))
    );

    app.set_input("/profile none".into());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchProfile(None))
    );

    // Busy guard rejects both direct `/profile` and confirming a picker selection.
    app.submit_user_message("working".into(), Vec::new());
    app.set_input("/profile writing".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let busy_notice = app
        .notices()
        .get(crate::app::PROFILE_SWITCH_NOTICE_KEY)
        .expect("busy warning notice");
    assert_eq!(busy_notice.severity, NoticeSeverity::Warn);
    assert!(busy_notice.message.contains("while a turn is active"));
}

#[test]
fn profile_command_warns_in_daemon_mode_and_when_no_profiles_configured() {
    let mut daemon_app = test_app().with_daemon_mode(true);
    daemon_app.set_input("/profile".into());
    assert_eq!(daemon_app.handle_key(key(KeyCode::Enter)), None);
    assert!(
        daemon_app
            .notices()
            .get(crate::app::PROFILE_SWITCH_NOTICE_KEY)
            .is_some_and(|n| n.message.contains("daemon mode"))
    );

    let empty_wire: Arc<dyn ox_core::client::Wire> = Arc::new(ScriptedWire::from_turns([]));
    let empty_resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&empty_wire),
        None,
        ResolvedModelTarget {
            wire: empty_wire,
            model: TEST_MODEL.to_owned(),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        },
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        ModelCatalog::default(),
    ));
    let mut empty_app = test_app().with_model_resolver(empty_resolver);
    empty_app.set_input("/profile".into());
    assert_eq!(empty_app.handle_key(key(KeyCode::Enter)), None);
    assert!(
        empty_app
            .notices()
            .get(crate::app::PROFILE_SWITCH_NOTICE_KEY)
            .is_some_and(|n| n.message.contains("No profiles configured"))
    );
}
