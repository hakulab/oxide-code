use crossterm::event::KeyCode;
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMode};
use ox_core::client::StopReason;
use ox_core::compaction::CompactionTrigger;
use ox_core::message::Message;

use super::super::{App, AppAction, FullscreenMode, TranscriptEntry};
use super::{alt, ctrl, key, shift, test_app, type_text};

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
            "no user turns to rewind to".into()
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
}

#[test]
fn fullscreen_rewind_ctrl_o_toggles_expand_and_esc_restores_saved_state() {
    let mut app = app_with_three_turns();
    assert!(!app.expanded());

    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(ctrl('o')), None);
    assert!(app.expanded());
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
            prefill: Some("second turn".into()),
        })
    );
    assert!(app.fullscreen().is_none());
    assert_eq!(app.input(), "");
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
    assert!(app.expanded());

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
