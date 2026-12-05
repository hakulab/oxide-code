use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::Message;

use super::super::{App, AppAction, FullscreenMode, TranscriptEntry};

use super::{key, type_text};

#[test]
fn rewind_picker_navigates_and_rewinds_with_and_without_prefill() {
    let mut app = App::new("gemini-4-hydrogen");

    // Empty history shows a system notice.
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.fullscreen().is_none());
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "no user turns to rewind to".into()
        ))
    );

    // Populate two completed turns (second has a long prompt to exercise preview truncation).
    let long_prompt = "second turn prompt with enough words to exceed sixty characters easily";
    app.submit_user_message("first turn".into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("reply 1".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("first turn"), Message::assistant("reply 1")],
    });

    app.submit_user_message(long_prompt.into(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("reply 2".into()));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![
            Message::user("first turn"),
            Message::assistant("reply 1"),
            Message::user(long_prompt),
            Message::assistant("reply 2"),
        ],
    });

    // Open /rewind, dismiss with Esc, and verify no state changed.
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.fullscreen().is_none());
    assert_eq!(app.messages().len(), 4);

    // Open /rewind (starts on turn #2), confirm -> truncates and prefills composer.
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
    assert_eq!(app.messages().len(), 2);
    assert_eq!(app.input(), long_prompt);

    // Open /rewind --no-prefill, confirm turn #1 -> truncates without overwriting composer.
    app.set_input(String::new());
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
    assert_eq!(app.messages(), []);
    assert_eq!(app.input(), "");

    // Busy guard blocks /rewind.
    app.submit_user_message("busy turn".into(), Vec::new());
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.fullscreen().is_none());
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Cannot rewind while the agent is busy.".into()
        ))
    );
}

#[test]
fn fullscreen_rewind_navigation_scroll_expand_and_fork() {
    let mut app = App::new("gemini-4-hydrogen");
    app.replace_messages(vec![
        Message::user("first turn"),
        Message::assistant("reply 1"),
        Message::user("second turn"),
        Message::assistant("reply 2"),
        Message::user("third turn"),
        Message::assistant("reply 3"),
    ]);
    assert!(!app.expanded());

    // Open /rewind: starts at last turn (index 2 of 3).
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let selected = |a: &App| match a.fullscreen() {
        Some(FullscreenMode::Rewind(s)) => (s.selected_turn, s.scroll.get()),
        _ => panic!("expected fullscreen rewind"),
    };
    assert_eq!(selected(&app), (2, 0));

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(selected(&app).0, 1);
    assert_eq!(app.handle_key(key(KeyCode::Char('k'))), None);
    assert_eq!(selected(&app).0, 0);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(selected(&app).0, 0);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(selected(&app).0, 1);
    assert_eq!(app.handle_key(key(KeyCode::Char('j'))), None);
    assert_eq!(selected(&app).0, 2);
    assert_eq!(app.handle_key(key(KeyCode::BackTab)), None);
    assert_eq!(selected(&app).0, 1);
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(selected(&app).0, 2);

    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
        None
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
        None
    );
    assert_eq!(selected(&app).1, 2);
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
        None
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT)),
        None
    );
    assert_eq!(selected(&app).1, 0);

    // Ctrl+O toggles expanded; Esc restores saved_expanded.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        None
    );
    assert!(app.expanded());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.fullscreen().is_none());
    assert!(!app.expanded());

    // Open /rewind, select turn #2 (index 1), press 'f' -> forks and prefills composer.
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Char('f'))),
        Some(AppAction::Fork(Some(1)))
    );
    assert!(app.fullscreen().is_none());
    assert_eq!(app.input(), "second turn");
}
