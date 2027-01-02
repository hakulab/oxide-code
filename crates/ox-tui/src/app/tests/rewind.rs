use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crossterm::event::KeyCode;
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMode};
use ox_core::client::StopReason;
use ox_core::compaction::CompactionTrigger;
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_core::session::{
    ConflictPolicy, FileRestorePlan, PlannedFileRestore, RestoreConflict, RestoreOp, SessionStore,
};
use ox_core::test_support::TEST_MODEL;
use ox_protocol::plugin::FileChangeSnapshot;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

use super::super::{App, AppAction, FullscreenMode, RewindMode, TranscriptEntry};
use super::{alt, ctrl, key, shift, test_app, type_text};
use crate::input::overlay::Overlay;

const LONG_SECOND_PROMPT: &str =
    "second turn prompt with enough words to exceed sixty characters easily";

fn app_with_two_completed_turns() -> App {
    let mut app = test_app();
    app.submit_user_message("first turn".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("reply 1".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("first turn"), Message::assistant("reply 1")],
    });

    app.submit_user_message(LONG_SECOND_PROMPT.into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("reply 2".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![
            Message::user("first turn"),
            Message::assistant("reply 1"),
            Message::user(LONG_SECOND_PROMPT),
            Message::assistant("reply 2"),
        ],
    });
    app
}

fn app_with_three_turns() -> App {
    let mut app = test_app();
    app.replace_transcript_from_messages(vec![
        Message::user("first turn"),
        Message::assistant("reply 1"),
        Message::user("second turn"),
        Message::assistant("reply 2"),
        Message::user("third turn"),
        Message::assistant("reply 3"),
    ]);
    app
}

fn rewind_selected_and_scroll(app: &App) -> (usize, u16) {
    match app.fullscreen() {
        Some(FullscreenMode::Rewind(s)) => (s.selected_turn, s.scroll.get()),
        _ => panic!("expected fullscreen rewind"),
    }
}

fn rewind_viewport_state(app: &App) -> (usize, u16, bool) {
    match app.fullscreen() {
        Some(FullscreenMode::Rewind(s)) => (
            s.selected_turn,
            s.scroll.get(),
            s.needs_scroll_to_selected.get(),
        ),
        _ => panic!("expected fullscreen rewind"),
    }
}

fn app_with_keymap_and_two_turns(toml_src: &str) -> App {
    let cfg: crate::input::keymap::KeybindingsConfig =
        toml::from_str(toml_src).expect("parse keybindings");
    let keymap = crate::Keymap::from_config(&cfg).expect("build keymap");
    let mut app = test_app().with_keymap(keymap);
    app.set_viewport_height(24);
    app.replace_transcript_from_messages(vec![
        Message::user("first turn"),
        Message::assistant("reply 1"),
        Message::user("second turn"),
        Message::assistant("reply 2"),
    ]);
    app
}

#[test]
fn rewind_command_reports_notice_when_history_is_empty() {
    let mut app = test_app();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.fullscreen().is_none());
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "No user turns to rewind to.".into()
        ))
    );
}

#[test]
fn rewind_picker_esc_dismisses_without_modifying_history() {
    let mut app = app_with_two_completed_turns();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.fullscreen().is_none());
    assert_eq!(app.messages().len(), 4);
}

#[test]
fn compaction_during_a_peer_turn_closes_the_rewind_picker() {
    let mut app = app_with_three_turns();
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    app.submit_user_message("peer message".into(), Vec::new());
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));

    let summary = "<compaction-summary>Earlier turns</compaction-summary>";
    let mut messages = vec![Message::user(summary), Message::user("peer message")];
    app.apply_agent_event(AgentEvent::Compacted {
        before_messages: app.messages().len(),
        after_messages: messages.len(),
        summary_chars: summary.len(),
        trigger: CompactionTrigger::Auto,
        messages: messages.clone(),
    });
    messages.push(Message::assistant("reply"));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: messages.clone(),
    });

    assert!(app.fullscreen().is_none());
    assert_eq!(app.messages(), messages);
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
}

#[test]
fn rewind_picker_confirm_defers_mutation_until_apply_rewind() {
    let mut app = app_with_two_completed_turns();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Rewind {
            turn_index: 1,
            prefill: true,
        })
    );
    assert!(app.fullscreen().is_none());
    // UI state must stay untouched until the runner confirms persistence and calls apply_rewind.
    assert_eq!(app.messages().len(), 4);
    assert_eq!(app.input(), "");

    app.apply_rewind(1, true);
    assert_eq!(app.messages().len(), 2);
    assert_eq!(app.input(), LONG_SECOND_PROMPT);
}

#[test]
fn rewind_picker_no_prefill_emits_action_and_truncates_without_overwriting_composer() {
    let mut app = test_app();
    app.submit_user_message("first turn".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("reply 1".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("first turn"), Message::assistant("reply 1")],
    });

    type_text(&mut app, "/rewind --no-prefill");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Rewind {
            turn_index: 0,
            prefill: false,
        })
    );
    assert!(app.fullscreen().is_none());
    assert_eq!(app.messages().len(), 2);
    assert_eq!(app.input(), "");

    app.apply_rewind(0, false);
    assert_eq!(app.messages(), []);
    assert_eq!(app.input(), "");
}

#[test]
fn fullscreen_rewind_navigates_turns_and_scrolls_viewport() {
    let mut app = app_with_three_turns();
    assert!(!app.expanded());

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(rewind_selected_and_scroll(&app), (2, 0));

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(rewind_selected_and_scroll(&app).0, 1);
    assert_eq!(app.handle_key(key('k')), None);
    assert_eq!(rewind_selected_and_scroll(&app).0, 0);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(rewind_selected_and_scroll(&app).0, 0);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(rewind_selected_and_scroll(&app).0, 1);
    assert_eq!(app.handle_key(key('j')), None);
    assert_eq!(rewind_selected_and_scroll(&app).0, 2);
    assert_eq!(app.handle_key(key(KeyCode::BackTab)), None);
    assert_eq!(rewind_selected_and_scroll(&app).0, 1);
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(rewind_selected_and_scroll(&app).0, 2);

    assert_eq!(app.handle_key(shift(KeyCode::Up)), None);
    assert_eq!(app.handle_key(shift(KeyCode::Up)), None);
    assert_eq!(rewind_selected_and_scroll(&app).1, 2);
    assert_eq!(app.handle_key(shift(KeyCode::Down)), None);
    assert_eq!(app.handle_key(shift(KeyCode::Down)), None);
    assert_eq!(rewind_selected_and_scroll(&app).1, 0);

    // Pressing `q` cancels fullscreen rewind via DismissPolicy::EscOrQ.
    assert_eq!(app.handle_key(key('q')), None);
    assert!(app.fullscreen().is_none());
}

#[test]
fn fullscreen_rewind_ctrl_o_toggles_rewind_expand_without_mutating_main() {
    let mut app = app_with_three_turns();
    assert!(!app.expanded());

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(ctrl('o')), None);
    assert!(matches!(
        app.fullscreen(),
        Some(FullscreenMode::Rewind(state)) if state.expand.default_expanded()
    ));
    assert!(!app.expanded());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.fullscreen().is_none());
    assert!(!app.expanded());
}

#[test]
fn fullscreen_rewind_f_forks_selected_turn_and_defers_composer_prefill() {
    let mut app = app_with_three_turns();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(
        app.handle_key(key('f')),
        Some(AppAction::Fork {
            turn_index: Some(1),
            prefill: Some(vec![ContentBlock::Text {
                text: "second turn".into(),
                citations: Vec::new(),
            }]),
        })
    );
    assert!(app.fullscreen().is_none());
    assert_eq!(app.input(), "");
}

#[test]
fn apply_rewind_and_fork_rewind_restore_interleaved_inline_attachments() {
    let attachment = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("diagram.png".into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };
    let blocks = vec![
        ContentBlock::Text {
            text: "Compare ".into(),
            citations: Vec::new(),
        },
        attachment.clone(),
        ContentBlock::Text {
            text: " with logs".into(),
            citations: Vec::new(),
        },
    ];
    let history = vec![
        Message::user_blocks(blocks.clone()),
        Message::assistant("done"),
    ];

    let mut fork_app = test_app().with_messages(history.clone());
    type_text(&mut fork_app, "/rewind");
    assert_eq!(fork_app.handle_key(key(KeyCode::Enter)), None);
    let Some(AppAction::Fork {
        turn_index: Some(0),
        prefill: Some(prefill_blocks),
    }) = fork_app.handle_key(key('f'))
    else {
        panic!("expected Fork action with block prefill");
    };
    assert_eq!(prefill_blocks, blocks);
    fork_app.load_composer_blocks(prefill_blocks);
    assert_eq!(
        fork_app.input(),
        "Compare [◫ Image #2: diagram.png] with logs"
    );
    let Some(AppAction::Submit { content, .. }) = fork_app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action after fork prefill");
    };
    assert_eq!(content, blocks);

    let mut rewind_app = test_app().with_messages(history);
    assert!(rewind_app.apply_rewind(0, true).is_some());
    assert_eq!(
        rewind_app.input(),
        "Compare [◫ Image #1: diagram.png] with logs"
    );
    let Some(AppAction::Submit { content, .. }) = rewind_app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action after rewind prefill");
    };
    assert_eq!(content, blocks);
}

#[test]
fn apply_rewind_with_prefill_reseeds_attachment_numbering_to_remaining_history() {
    let img = |name: &str| ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some(name.into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };
    let history = vec![
        Message::user_blocks(vec![
            ContentBlock::Text {
                text: "turn one ".into(),
                citations: Vec::new(),
            },
            img("a.png"),
        ]),
        Message::assistant("ok"),
        Message::user_blocks(vec![
            ContentBlock::Text {
                text: "turn two ".into(),
                citations: Vec::new(),
            },
            img("b.png"),
            img("c.png"),
        ]),
        Message::assistant("done"),
    ];

    let mut app = test_app().with_messages(history);
    assert!(app.apply_rewind(1, true).is_some());
    assert_eq!(
        app.input(),
        "turn two [◫ Image #2: b.png] [◫ Image #3: c.png]"
    );

    app.attach_bytes(b"\x89PNG\r\n\x1a\nfake", "image/png", Some("d.png".into()));
    assert_eq!(
        app.input(),
        "turn two [◫ Image #2: b.png] [◫ Image #3: c.png][◫ Image #4: d.png]"
    );

    // A Backspace-deleted draft chip in `undo_stack` must not inflate rewind or fork prefill.
    let mut undo_rewind_app = test_app().with_messages(vec![
        Message::user_blocks(vec![img("a.png")]),
        Message::assistant("ok"),
        Message::user_blocks(vec![img("b.png")]),
        Message::assistant("done"),
    ]);
    undo_rewind_app.attach_bytes(
        b"\x89PNG\r\n\x1a\nfake",
        "image/png",
        Some("tmp.png".into()),
    );
    assert_eq!(undo_rewind_app.input(), "[◫ Image #3: tmp.png]");
    assert_eq!(undo_rewind_app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(undo_rewind_app.input(), "");
    assert!(undo_rewind_app.apply_rewind(1, true).is_some());
    assert_eq!(undo_rewind_app.input(), "[◫ Image #2: b.png]");

    undo_rewind_app.attach_bytes(
        b"\x89PNG\r\n\x1a\nfake",
        "image/png",
        Some("tmp2.png".into()),
    );
    assert_eq!(
        undo_rewind_app.input(),
        "[◫ Image #2: b.png][◫ Image #3: tmp2.png]"
    );
    assert_eq!(undo_rewind_app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(undo_rewind_app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(undo_rewind_app.input(), "");
    undo_rewind_app.load_composer_blocks(vec![img("b.png")]);
    assert_eq!(undo_rewind_app.input(), "[◫ Image #2: b.png]");
}

#[test]
fn fullscreen_rewind_honors_custom_viewport_keybindings() {
    let mut app = app_with_keymap_and_two_turns(indoc! {r#"
        "scroll-up" = "Alt+K"
        "scroll-down" = "Alt+J"
        "page-up" = "Ctrl+B"
        "page-down" = "Ctrl+F"
        "toggle-expand" = "Ctrl+T"
    "#});

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(rewind_viewport_state(&app), (1, 0, true));

    app.handle_key(shift(KeyCode::Up));
    app.handle_key(key(KeyCode::PageUp));
    app.handle_key(ctrl('o'));
    assert_eq!(rewind_viewport_state(&app), (1, 0, true));
    assert!(!app.expanded());

    app.handle_key(alt('k'));
    assert_eq!(rewind_viewport_state(&app), (1, 1, false));
    app.handle_key(alt('j'));
    assert_eq!(rewind_viewport_state(&app), (1, 0, false));

    app.handle_key(ctrl('b'));
    assert_eq!(rewind_viewport_state(&app), (1, 22, false));
    app.handle_key(ctrl('f'));
    assert_eq!(rewind_viewport_state(&app), (1, 0, false));

    app.handle_key(ctrl('t'));
    assert!(matches!(
        app.fullscreen(),
        Some(FullscreenMode::Rewind(state)) if state.expand.default_expanded()
    ));
    assert!(!app.expanded());

    app.handle_key(key(KeyCode::Up));
    assert_eq!(rewind_viewport_state(&app), (0, 0, true));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.fullscreen().is_none());
    assert!(!app.expanded());
}

#[test]
fn fullscreen_rewind_ignores_unbound_viewport_keys() {
    let mut app = app_with_keymap_and_two_turns(indoc! {r#"
        "scroll-up" = []
        "scroll-down" = []
        "page-up" = []
        "page-down" = []
        "toggle-expand" = []
    "#});

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    app.handle_key(shift(KeyCode::Up));
    app.handle_key(shift(KeyCode::Down));
    app.handle_key(key(KeyCode::PageUp));
    app.handle_key(key(KeyCode::PageDown));
    app.handle_key(ctrl('o'));
    assert_eq!(rewind_viewport_state(&app), (1, 0, true));
    assert!(!app.expanded());

    app.handle_key(key('k'));
    assert_eq!(rewind_viewport_state(&app).0, 0);
    app.handle_key(key(KeyCode::Esc));
    assert!(app.fullscreen().is_none());
}

fn app_with_injected_shell_between_turns() -> App {
    let mut app = test_app();
    app.submit_user_message("first turn".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("reply 1".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("first turn"), Message::assistant("reply 1")],
    });
    app.record_shell_result("git status".into(), "clean".into(), Some(0), true);
    app.record_shell_result("pwd".into(), "/work".into(), Some(0), false);
    let messages_before_second = app.messages().to_vec();
    app.submit_user_message("second turn".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("reply 2".into()));
    let mut final_messages = messages_before_second;
    final_messages.push(Message::user("second turn"));
    final_messages.push(Message::assistant("reply 2"));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: final_messages,
    });
    app
}

#[test]
fn apply_rewind_keeps_messages_and_entries_in_sync_with_injected_shell_turns() {
    let mut app = app_with_injected_shell_between_turns();

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    match app.fullscreen() {
        Some(FullscreenMode::Rewind(state)) => {
            assert_eq!(state.turn_count, 3);
            assert_eq!(state.selected_turn, 2);
        }
        other => panic!("expected fullscreen rewind, got {other:?}"),
    }

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("render rewind with injected shell");
    let hit_targets: Vec<_> = (0..24)
        .filter_map(|row| app.hit_map().borrow().hit_test(2, row))
        .collect();
    assert!(hit_targets.contains(&crate::render::hit_map::HitTarget::RewindTurn(0)));
    assert!(hit_targets.contains(&crate::render::hit_map::HitTarget::RewindTurn(1)));
    assert!(hit_targets.contains(&crate::render::hit_map::HitTarget::RewindTurn(2)));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

    assert_eq!(app.apply_rewind(2, false).as_deref(), Some("second turn"));
    assert_eq!(app.messages().len(), 3);
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::User("first turn".into()),
            TranscriptEntry::Assistant("reply 1".into()),
            TranscriptEntry::Shell {
                command: "git status".into(),
                output: "clean".into(),
                exit_code: Some(0),
                injected: true,
            },
            TranscriptEntry::Shell {
                command: "pwd".into(),
                output: "/work".into(),
                exit_code: Some(0),
                injected: false,
            },
            TranscriptEntry::System("rewound to before turn #3".into()),
        ]
    );

    assert_eq!(
        app.apply_rewind(1, false).as_deref(),
        Some(indoc! {"
            $ git status
            (exit 0)
            clean"
        })
    );
    assert_eq!(app.messages().len(), 2);
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::User("first turn".into()),
            TranscriptEntry::Assistant("reply 1".into()),
            TranscriptEntry::System("rewound to before turn #2".into()),
        ]
    );

    assert_eq!(app.apply_rewind(0, false).as_deref(), Some("first turn"));
    assert_eq!(app.messages(), []);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::System("rewound to before turn #1".into())]
    );
}

#[test]
fn steering_injected_followed_by_error_keeps_messages_and_rewind_in_sync() {
    let mut app = test_app();
    app.submit_user_message("initial turn".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("partial reply".into()));
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("steered turn"),
        mode: SteeringMode::Queue,
        origin: ox_core::agent::SteeringOrigin::User,
    });
    app.apply_agent_event(AgentEvent::Error("wire dropped".into()));

    assert_eq!(
        app.messages(),
        &[Message::user("initial turn"), Message::user("steered turn")]
    );
    assert!(!app.is_busy());

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    match app.fullscreen() {
        Some(FullscreenMode::Rewind(state)) => {
            assert_eq!(state.turn_count, 2);
            assert_eq!(state.selected_turn, 1);
        }
        other => panic!("expected rewind fullscreen, got {other:?}"),
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Rewind {
            turn_index: 1,
            prefill: true,
        })
    );
    app.apply_rewind(1, true);
    assert_eq!(app.input(), "steered turn");
    assert_eq!(app.messages(), &[Message::user("initial turn")]);
}

#[test]
fn steering_injected_followed_by_done_does_not_duplicate_messages() {
    let mut app = test_app();
    app.submit_user_message("initial turn".into(), Vec::new());
    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("steered turn"),
        mode: SteeringMode::Queue,
        origin: ox_core::agent::SteeringOrigin::User,
    });
    assert_eq!(app.messages().len(), 2);

    let final_messages = vec![
        Message::user("initial turn"),
        Message::assistant("first reply"),
        Message::user("steered turn"),
        Message::assistant("second reply"),
    ];
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 2,
        messages: final_messages.clone(),
    });
    assert_eq!(app.messages(), final_messages.as_slice());
}

#[test]
fn rewind_mode_overlay_dispatches_modes_and_cancel() {
    let mut app = app_with_two_completed_turns().with_cwd("/repo");
    let clean_plan = FileRestorePlan {
        entries: vec![
            PlannedFileRestore {
                path: PathBuf::from("/repo/src/lib.rs"),
                op: RestoreOp::RestoreContent {
                    pre_blob_sha256: "abc".into(),
                    pre_mode: Some(0o644),
                },
                expected_post_sha256: "def".into(),
                conflict: None,
            },
            PlannedFileRestore {
                path: PathBuf::from("/repo/src/new.rs"),
                op: RestoreOp::DeleteCreated,
                expected_post_sha256: "123".into(),
                conflict: None,
            },
        ],
        bash_commands: vec!["cargo test".into()],
    };

    app.open_rewind_mode_overlay(1, true, clean_plan.clone());
    match app.overlay() {
        Some(Overlay::Select {
            title,
            list,
            details,
            ..
        }) => {
            assert!(title.contains("2 files"));
            assert_eq!(list.items.len(), 3);
            assert!(
                details
                    .iter()
                    .any(|line| line.contains("restore: src/lib.rs"))
            );
            assert!(
                details
                    .iter()
                    .any(|line| line.contains("delete: src/new.rs"))
            );
            assert!(details.iter().any(|line| line.contains("cargo test")));
        }
        other => panic!("expected rewind mode select overlay, got {other:?}"),
    }

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());

    app.open_rewind_mode_overlay(1, true, clean_plan.clone());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ExecuteRewind {
            turn_index: 1,
            prefill: true,
            mode: RewindMode::ChatAndFiles,
            conflict_policy: ConflictPolicy::SkipConflicting,
        })
    );

    app.open_rewind_mode_overlay(1, true, clean_plan.clone());
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ExecuteRewind {
            turn_index: 1,
            prefill: true,
            mode: RewindMode::ChatOnly,
            conflict_policy: ConflictPolicy::SkipConflicting,
        })
    );

    app.open_rewind_mode_overlay(1, false, clean_plan);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ExecuteRewind {
            turn_index: 1,
            prefill: false,
            mode: RewindMode::FilesOnly,
            conflict_policy: ConflictPolicy::SkipConflicting,
        })
    );
}

#[test]
fn rewind_conflict_overlay_dispatches_skip_overwrite_and_cancel() {
    let mut app = app_with_two_completed_turns().with_cwd("/repo");
    let conflict_plan = FileRestorePlan {
        entries: vec![
            PlannedFileRestore {
                path: PathBuf::from("/repo/src/lib.rs"),
                op: RestoreOp::RestoreContent {
                    pre_blob_sha256: "abc".into(),
                    pre_mode: Some(0o644),
                },
                expected_post_sha256: "def".into(),
                conflict: Some(RestoreConflict::ModifiedExternally {
                    expected_sha256: "def".into(),
                    actual_sha256: "999".into(),
                }),
            },
            PlannedFileRestore {
                path: PathBuf::from("/repo/src/new.rs"),
                op: RestoreOp::DeleteCreated,
                expected_post_sha256: "123".into(),
                conflict: Some(RestoreConflict::DeletedExternally),
            },
        ],
        bash_commands: Vec::new(),
    };

    // ChatOnly bypasses conflict confirmation overlay.
    app.open_rewind_mode_overlay(0, true, conflict_plan.clone());
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ExecuteRewind {
            turn_index: 0,
            prefill: true,
            mode: RewindMode::ChatOnly,
            conflict_policy: ConflictPolicy::SkipConflicting,
        })
    );

    app.open_rewind_mode_overlay(0, true, conflict_plan.clone());
    assert_non_filterable_select(&mut app);
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_non_filterable_select(&mut app);
    match app.overlay() {
        Some(Overlay::Select {
            title,
            list,
            details,
            ..
        }) => {
            assert!(title.contains("2 files"));
            assert!(list.items[0].label.contains("no files will be restored"));
            assert!(list.items[1].label.contains("overwrite or delete"));
            assert!(
                details
                    .iter()
                    .any(|line| line.contains("src/lib.rs (modified externally, will overwrite)"))
            );
            assert!(
                details
                    .iter()
                    .any(|line| line.contains("src/new.rs (deleted externally, will delete)"))
            );
        }
        other => panic!("expected conflict confirm overlay, got {other:?}"),
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ExecuteRewind {
            turn_index: 0,
            prefill: true,
            mode: RewindMode::ChatAndFiles,
            conflict_policy: ConflictPolicy::SkipConflicting,
        })
    );

    app.open_rewind_mode_overlay(0, true, conflict_plan.clone());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ExecuteRewind {
            turn_index: 0,
            prefill: true,
            mode: RewindMode::ChatAndFiles,
            conflict_policy: ConflictPolicy::OverwriteConflicting,
        })
    );

    app.open_rewind_mode_overlay(0, true, conflict_plan);
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
}

#[test]
fn rewind_mode_overlay_budgets_details_to_six_lines_preserving_bash_warning() {
    let mut app = app_with_two_completed_turns().with_cwd("/repo");
    let entries = (0..10)
        .map(|i| PlannedFileRestore {
            path: PathBuf::from(format!("/repo/src/file_{i}.rs")),
            op: RestoreOp::DeleteCreated,
            expected_post_sha256: "abc".into(),
            conflict: None,
        })
        .collect();
    let plan = FileRestorePlan {
        entries,
        bash_commands: vec!["cargo build".into(), "cargo test".into()],
    };
    app.open_rewind_mode_overlay(0, true, plan);
    let Some(Overlay::Select { details, .. }) = app.overlay() else {
        panic!("expected mode overlay");
    };
    assert_eq!(details.len(), 6);
    assert!(
        details
            .iter()
            .any(|line| line.contains("... and 6 more files"))
    );
    assert!(
        details
            .last()
            .is_some_and(|line| line.contains("2 bash commands will not be undone"))
    );
}

#[test]
fn rewind_picker_shows_file_badges_and_footer_count_when_snapshots_exist() {
    let store = SessionStore::open_in_memory().expect("open store");
    store
        .create_session("s1", "Demo", TEST_MODEL, "/tmp")
        .expect("create");
    store
        .record_file_snapshots(
            "s1",
            "call-1",
            &[
                FileChangeSnapshot {
                    path: PathBuf::from("/tmp/a.rs"),
                    existed: false,
                    staged_pre_path: None,
                    pre_size_bytes: None,
                    pre_mode: None,
                    oversized: false,
                    post_sha256: "aaa".into(),
                },
                FileChangeSnapshot {
                    path: PathBuf::from("/tmp/b.rs"),
                    existed: false,
                    staged_pre_path: None,
                    pre_size_bytes: None,
                    pre_mode: None,
                    oversized: false,
                    post_sha256: "bbb".into(),
                },
            ],
        )
        .expect("record snapshots");
    let msgs = vec![
        Message::user("first turn"),
        Message::new(
            Role::Assistant,
            vec![ContentBlock::ToolCall {
                id: "call-1".into(),
                name: "write".into(),
                arguments: json!({}),
                thought_signature: None,
                wire: None,
            }],
        ),
        Message::user("second turn"),
        Message::assistant("reply 2"),
    ];
    for msg in &msgs {
        store.append_message("s1", msg).expect("append");
    }

    let mut app = test_app().with_session_store(Arc::new(Mutex::new(store)));
    app.set_session_id("s1".to_owned());
    app.replace_transcript_from_messages(msgs);

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    match app.fullscreen() {
        Some(FullscreenMode::Rewind(state)) => {
            assert_eq!(state.per_turn_file_counts, vec![2, 0]);
            assert_eq!(state.cumulative_file_counts, vec![2, 0]);
        }
        other => panic!("expected rewind fullscreen, got {other:?}"),
    }

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    let backend = TestBackend::new(100, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("draw");
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        rendered.contains("[2 files]"),
        "expected per-turn badge: {rendered}"
    );
    assert!(
        rendered.contains("Rewind [turn 1/2, 2 files to restore]"),
        "expected cumulative footer count: {rendered}"
    );
}

fn assert_non_filterable_select(app: &mut App) {
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select {
            filterable: false,
            ..
        })
    ));
    assert_eq!(app.handle_key(key('x')), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select { list, .. }) if list.query.is_empty()
    ));
}
