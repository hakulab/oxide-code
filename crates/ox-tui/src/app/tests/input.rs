use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use indoc::indoc;
use ox_core::agent::{
    AgentEvent, AgentStopReason, SteeringMessage, SteeringMode, steering_channel,
};
use ox_core::client::StopReason;
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::test_support::SessionSeed;

use super::super::{
    AppAction, AppStatus, FullscreenMode, QUIT_CONFIRM_WINDOW, ToolCallStatus, TranscriptEntry,
};
use super::{alt, ctrl, key, shift, super_key, test_app, test_app_with_sessions, type_text};
use crate::input::keymap::{CommandId, KeyChord, KeyMatch};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::style::config::resolve_tui_config;

#[test]
fn handle_key_edits_input_and_submits() {
    let mut app = test_app();

    let release = KeyEvent {
        code: KeyCode::Char('x'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release,
        state: KeyEventState::NONE,
    };
    assert_eq!(app.handle_key(release), None);
    assert_eq!(app.input(), "");

    app.handle_key(key('h'));
    app.handle_key(key('é'));
    app.handle_key(key(KeyCode::Left));
    app.handle_key(key('i'));
    assert_eq!(app.input(), "hié");

    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.input(), "hé");

    app.handle_key(key(KeyCode::Home));
    app.handle_key(key(KeyCode::Delete));
    assert_eq!(app.input(), "é");

    app.handle_key(key(KeyCode::End));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(shift(KeyCode::Enter));
    app.handle_key(key('2'));
    assert_eq!(app.input(), "é\n2");

    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: "é\n2".into(),
            attachments: Vec::new(),
            loaded_skills: Vec::new(),
        })
    );
    assert_eq!(app.input(), "");
    assert_eq!(app.cursor(), 0);

    app.handle_key(key(' '));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
}

#[test]
fn handle_key_scrolls_and_toggles_expand() {
    let mut app = test_app();

    app.handle_key(shift(KeyCode::Up));
    assert_eq!(app.scroll(), 1);
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll(), 6);
    app.handle_key(shift(KeyCode::Down));
    assert_eq!(app.scroll(), 5);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.scroll(), 0);
    app.handle_key(shift(KeyCode::Down));
    assert_eq!(app.scroll(), 0);

    app.handle_key(ctrl('o'));
    assert!(app.expanded());
    app.handle_key(ctrl('o'));
    assert!(!app.expanded());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(!app.should_quit());
}

#[test]
fn quit_command_exits_immediately_from_key_and_palette() {
    let mut app = test_app();
    app.keymap_mut().bind(KeyChord::ctrl('q'), CommandId::Quit);
    type_text(&mut app, "draft");
    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    assert_eq!(app.handle_key(ctrl('q')), Some(AppAction::Quit));
    assert!(app.should_quit());
    assert_eq!(app.quit_confirm_hint(), None);

    let mut palette_app = test_app();
    palette_app
        .keymap_mut()
        .bind(KeyChord::ctrl('q'), CommandId::Quit);
    type_text(&mut palette_app, "unsent");
    palette_app.open_palette();
    type_text(&mut palette_app, "Ctrl+Q");
    assert_eq!(
        palette_app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Quit)
    );
    assert!(palette_app.should_quit());
}

#[test]
fn ctrl_d_deletes_at_cursor_when_non_empty_and_quits_on_double_press_when_empty() {
    let mut app = test_app();
    type_text(&mut app, "ab");

    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.handle_key(ctrl('d')), None);
    assert_eq!(app.input(), "a");
    assert!(!app.should_quit());

    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.handle_key(ctrl('d')), None);
    assert_eq!(app.input(), "");
    assert!(!app.should_quit());

    assert_eq!(app.handle_key(ctrl('d')), None);
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+D again to exit"));
    assert!(!app.should_quit());
    assert_eq!(app.handle_key(ctrl('d')), Some(AppAction::Quit));
    assert!(app.should_quit());
}

#[test]
fn unbound_alt_and_super_chords_do_not_insert_character() {
    let mut app = test_app();
    assert_eq!(app.handle_key(alt('x')), None);
    assert_eq!(app.handle_key(super_key('x')), None);
    assert_eq!(app.input(), "");
}

#[test]
fn execute_input_command_dispatches_editing_commands() {
    let mut app = test_app();
    type_text(&mut app, "one two three");

    app.execute_input_command(CommandId::MoveLineStart);
    app.execute_input_command(CommandId::MoveWordRight);
    app.execute_input_command(CommandId::KillToLineEnd);
    assert_eq!(app.input(), "one");

    app.execute_input_command(CommandId::Yank);
    assert_eq!(app.input(), "one two three");

    app.execute_input_command(CommandId::MoveLineEnd);
    app.execute_input_command(CommandId::KillWordLeft);
    assert_eq!(app.input(), "one two ");

    app.execute_input_command(CommandId::MoveWordLeft);
    app.execute_input_command(CommandId::KillWordRight);
    assert_eq!(app.input(), "one  ");

    app.execute_input_command(CommandId::KillToLineStart);
    assert_eq!(app.input(), " ");

    app.execute_input_command(CommandId::Undo);
    assert_eq!(app.input(), "one  ");
    app.execute_input_command(CommandId::Redo);
    assert_eq!(app.input(), " ");

    app.execute_input_command(CommandId::MoveCursorHome);
    app.execute_input_command(CommandId::InsertNewline);
    app.execute_input_command(CommandId::MoveCursorRight);
    app.execute_input_command(CommandId::Backspace);
    app.execute_input_command(CommandId::MoveCursorEnd);
    app.execute_input_command(CommandId::MoveCursorLeft);
    app.execute_input_command(CommandId::Delete);
    assert_eq!(app.input(), "");
}

#[test]
fn history_navigation_preserves_draft_deduplicates_and_resets_on_edit() {
    let mut app = test_app();

    app.handle_key(ctrl('p'));
    app.handle_key(ctrl('n'));
    assert_eq!(app.input(), "");

    for prompt in ["first", "second", "second"] {
        type_text(&mut app, prompt);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: prompt.into(),
                attachments: Vec::new(),
                loaded_skills: Vec::new(),
            })
        );
    }
    assert_eq!(app.history(), &["first", "second"]);

    type_text(&mut app, "my draft");
    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "second");
    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "first");
    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "first");

    app.handle_key(ctrl('n'));
    assert_eq!(app.input(), "second");
    app.handle_key(ctrl('n'));
    assert_eq!(app.input(), "my draft");

    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "second");
    app.handle_key(key('!'));
    assert_eq!(app.input(), "second!");
    app.handle_key(ctrl('n'));
    assert_eq!(app.input(), "second!");
}

#[test]
fn up_and_down_navigate_multiline_input_before_history_boundaries() {
    let mut app = test_app();

    for prompt in ["older prompt", "recent prompt"] {
        type_text(&mut app, prompt);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: prompt.into(),
                attachments: Vec::new(),
                loaded_skills: Vec::new(),
            })
        );
    }

    type_text(&mut app, "line one");
    app.handle_key(shift(KeyCode::Enter));
    type_text(&mut app, "line two");
    assert_eq!(app.input(), "line one\nline two");
    assert_eq!(app.cursor(), "line one\nline two".len());

    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.input(), "line one\nline two");
    assert_eq!(app.cursor(), "line one".len());

    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.input(), "line one\nline two");
    assert_eq!(app.cursor(), "line one\nline two".len());

    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.cursor(), "line one".len());
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.input(), "recent prompt");
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.input(), "older prompt");

    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.input(), "recent prompt");
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.input(), "line one\nline two");

    assert_eq!(app.scroll(), 0);
    app.handle_key(shift(KeyCode::Up));
    assert_eq!(app.scroll(), 1);
    assert_eq!(app.input(), "line one\nline two");
}

#[test]
fn undo_and_redo_chords_restore_and_reapply_input_edits() {
    let mut app = test_app();
    type_text(&mut app, "hello world");

    app.handle_key(ctrl('_'));
    assert_eq!(app.input(), "hello ");

    app.handle_key(super_key(shift('Z')));
    assert_eq!(app.input(), "hello world");
}

#[test]
fn reverse_search_opens_newest_first_filters_cycles_and_applies_or_discards() {
    let mut app = test_app();

    app.handle_key(ctrl('r'));
    assert!(app.overlay().is_none());

    for prompt in ["alpha one", "beta two", "alpha three"] {
        type_text(&mut app, prompt);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: prompt.into(),
                attachments: Vec::new(),
                loaded_skills: Vec::new(),
            })
        );
    }

    type_text(&mut app, "untouched");
    app.handle_key(ctrl('r'));
    assert_eq!(
        app.overlay().map(Overlay::filtered_items),
        Some(vec!["alpha three", "beta two", "alpha one"])
    );

    type_text(&mut app, "alpha");
    assert_eq!(
        app.overlay().map(Overlay::filtered_items),
        Some(vec!["alpha three", "alpha one"])
    );
    app.handle_key(ctrl('r'));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "alpha one");

    app.handle_key(ctrl('r'));
    assert!(app.overlay().is_some());
    app.handle_key(key(KeyCode::Esc));
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "alpha one");
}

#[test]
fn ctrl_g_opens_editor_only_when_idle() {
    let mut app = test_app();
    assert_eq!(app.handle_key(ctrl('g')), Some(AppAction::OpenEditor));

    app.submit_user_message("busy".into(), Vec::new());
    assert_eq!(app.handle_key(ctrl('g')), None);
}

#[test]
fn tui_config_overrides_mouse_capture_and_scroll_lines() {
    let default_app = test_app();
    assert!(default_app.mouse_capture());
    let disabled = default_app.with_mouse_capture(false);
    assert!(!disabled.mouse_capture());
    assert!(disabled.with_mouse_capture(true).mouse_capture());

    let table: toml::Table = toml::from_str(indoc! {"
        [input.mouse]
        capture = false
        scroll_lines = 5
    "})
    .expect("mouse config table");
    let tui_config = resolve_tui_config(None, None, &table).expect("resolve mouse config");
    let mut app = test_app().with_tui_config(tui_config);

    assert!(!app.mouse_capture());
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(
        app.scroll(),
        0,
        "mouse scroll should be ignored while mouse capture is disabled"
    );

    app.set_mouse_capture(true);
    assert!(app.mouse_capture());
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.scroll(), 5);

    let clamped_table: toml::Table = toml::from_str(indoc! {"
        [input.mouse]
        scroll_lines = 0
    "})
    .expect("clamped mouse table");
    let clamped = resolve_tui_config(None, None, &clamped_table).expect("resolve clamped config");
    assert_eq!(clamped.input.mouse.scroll_lines, 1);
}

#[test]
fn submit_while_busy_emits_queue_steering_and_ctrl_enter_emits_interrupt() {
    let mut app = test_app();

    type_text(&mut app, "idle");
    assert_eq!(app.handle_key(ctrl(KeyCode::Enter)), None);
    assert_eq!(app.input(), "idle");

    app.set_input(String::new());
    app.submit_user_message("initial".into(), Vec::new());
    assert!(app.is_busy());

    type_text(&mut app, "follow up");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Steer {
            message: SteeringMessage::text("follow up"),
            mode: SteeringMode::Queue,
        })
    );
    assert_eq!(app.input(), "");

    type_text(&mut app, "stop and switch");
    assert_eq!(
        app.handle_key(ctrl(KeyCode::Enter)),
        Some(AppAction::Steer {
            message: SteeringMessage::text("stop and switch"),
            mode: SteeringMode::Interrupt,
        })
    );
    assert_eq!(app.input(), "");

    app.apply_agent_event(AgentEvent::SteeringInjected {
        message: Message::user("stop and switch"),
        mode: SteeringMode::Interrupt,
        origin: ox_core::agent::SteeringOrigin::User,
    });
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::User("stop and switch".into()))
    );
    assert_eq!(
        app.messages().last(),
        Some(&Message::user("stop and switch"))
    );
}

#[test]
fn busy_steering_supports_text_and_attachment_submissions() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("shot.png");
    let pdf = dir.path().join("notes.pdf");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write pdf");

    let mut app = test_app().with_attachment_max_bytes(1024);
    app.submit_user_message("earlier prompt".into(), Vec::new());

    type_text(&mut app, "check image");
    app.handle_paste(png.display().to_string());
    assert_eq!(app.pending_attachments().len(), 1);
    let Some(AppAction::Steer {
        message: msg1,
        mode,
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected queued Steer action with attachment");
    };
    assert_eq!(mode, SteeringMode::Queue);
    assert_eq!(msg1.text, "check image");
    assert_eq!(msg1.attachments.len(), 1);
    assert_eq!(app.input(), "");
    assert_eq!(app.pending_attachments(), []);

    app.handle_paste(pdf.display().to_string());
    let Some(AppAction::Steer {
        message: msg2,
        mode,
    }) = app.handle_key(ctrl(KeyCode::Enter))
    else {
        panic!("expected interrupt Steer action for attachment-only");
    };
    assert_eq!(mode, SteeringMode::Interrupt);
    assert_eq!(msg2.text, "");
    assert_eq!(msg2.attachments.len(), 1);
    assert_eq!(app.pending_attachments(), []);
}

#[test]
fn up_arrow_recalls_queued_steering_atomically_when_composer_empty() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("shot.png");
    let pdf = dir.path().join("notes.pdf");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write pdf");

    let mut app = test_app().with_attachment_max_bytes(1024);
    type_text(&mut app, "earlier prompt");
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit { .. })
    ));
    app.submit_user_message("earlier prompt".into(), Vec::new());

    let (tx, rx) = steering_channel();
    app.set_active_steering(Some(tx.clone()));

    type_text(&mut app, "check image");
    app.handle_paste(png.display().to_string());
    let Some(AppAction::Steer {
        message: msg1,
        mode,
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected queued Steer action");
    };
    tx.send(msg1.clone(), mode).expect("enqueue msg1");

    app.handle_paste(pdf.display().to_string());
    let Some(AppAction::Steer {
        message: msg2,
        mode,
    }) = app.handle_key(ctrl(KeyCode::Enter))
    else {
        panic!("expected interrupt Steer action");
    };
    tx.send(msg2, mode).expect("enqueue msg2");
    assert_eq!(app.pending_steering().len(), 2);

    type_text(&mut app, "draft");
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.pending_steering().len(), 2);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.input(), "draft");
    assert_eq!(app.pending_steering().len(), 2);

    app.set_input("line1\nline2".into());
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "line1\nline2");
    assert_eq!(app.pending_steering().len(), 2);

    app.set_input(String::new());
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "");
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(
        app.pending_attachments()[0].label,
        "[application/pdf: notes.pdf]"
    );
    assert_eq!(app.pending_steering().len(), 1);

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(app.pending_steering().len(), 1);

    app.set_input(String::new());
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.pending_attachments(), []);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "check image");
    assert_eq!(app.cursor(), "check image".len());
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(app.pending_attachments()[0].label, "[image/png: shot.png]");
    assert_eq!(app.pending_steering(), Vec::new());

    tx.send(msg1, SteeringMode::Queue).expect("re-queue msg1");
    assert!(tx.pop_last().is_some());
    drop(rx);
    app.set_input(String::new());
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.pending_attachments(), []);
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "check image");
}

#[test]
fn bracketed_paste_inline_folded_atomic_backspace_expand_and_clear() {
    let mut app = test_app();

    app.handle_paste("hello\r\nworld\r!".into());
    assert_eq!(app.input(), "hello\nworld\n!");
    app.set_input(String::new());

    let long_paste = (1..=10)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    let expected_expanded = (1..=10)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    type_text(&mut app, "see: ");
    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "see: [Pasted text #1 +10 lines]");
    assert_eq!(app.expanded_input(), format!("see: {expected_expanded}"));

    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "see: ");

    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "see: [Pasted text #2 +10 lines]");
    for _ in 0.."[Pasted text #2 +10 lines]".len() {
        assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    }
    assert_eq!(app.handle_key(key(KeyCode::Delete)), None);
    assert_eq!(app.input(), "see: ");

    app.open_palette();
    app.handle_paste("ignored while overlay open".into());
    assert_eq!(app.input(), "see: ");
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "see: [Pasted text #3 +10 lines]");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: format!("see: {expected_expanded}"),
            attachments: Vec::new(),
            loaded_skills: Vec::new(),
        })
    );
    assert_eq!(app.input(), "");

    app.handle_paste(long_paste);
    assert_eq!(app.input(), "[Pasted text #1 +10 lines]");
    app.set_input(String::new());
    assert_eq!(app.expanded_input(), "");
}

#[test]
fn folded_paste_survives_clear_and_undo_on_submit() {
    let mut app = test_app();
    let long_paste = (1..=10)
        .map(|i| format!("payload line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    type_text(&mut app, "prefix ");
    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "prefix [Pasted text #1 +10 lines]");

    assert_eq!(app.handle_key(ctrl('c')), None);
    assert_eq!(app.input(), "");

    assert_eq!(app.handle_key(ctrl('_')), None);
    assert_eq!(app.input(), "prefix [Pasted text #1 +10 lines]");
    assert_eq!(app.expanded_input(), format!("prefix {long_paste}"));

    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: format!("prefix {long_paste}"),
            attachments: Vec::new(),
            loaded_skills: Vec::new(),
        })
    );
    assert_eq!(app.input(), "");
}

#[test]
fn killed_folded_paste_survives_submit_and_expands_on_yank() {
    let mut app = test_app();
    let long_paste = (1..=10)
        .map(|i| format!("yanked line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "[Pasted text #1 +10 lines]");

    assert_eq!(app.handle_key(ctrl('u')), None);
    assert_eq!(app.input(), "");

    type_text(&mut app, "other message");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: "other message".into(),
            attachments: Vec::new(),
            loaded_skills: Vec::new(),
        })
    );

    assert_eq!(app.handle_key(ctrl('y')), None);
    assert_eq!(app.input(), "[Pasted text #1 +10 lines]");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: long_paste,
            attachments: Vec::new(),
            loaded_skills: Vec::new(),
        })
    );
}

#[test]
fn paste_media_file_stages_removes_and_submits_attachments() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("diagram.png");
    let pdf = dir.path().join("spec.pdf");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write pdf");

    let mut app = test_app().with_attachment_max_bytes(1024);
    app.handle_paste(format!("{} {}", png.display(), pdf.display()));
    assert_eq!(app.input(), "");
    assert_eq!(app.pending_attachments().len(), 2);
    assert_eq!(
        app.pending_attachments()[0].label,
        "[image/png: diagram.png]"
    );
    assert_eq!(
        app.pending_attachments()[1].label,
        "[application/pdf: spec.pdf]"
    );

    assert_eq!(app.handle_key(ctrl('d')), None);
    assert!(!app.should_quit());

    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(
        app.pending_attachments()[0].label,
        "[image/png: diagram.png]"
    );

    let action = app.handle_key(key(KeyCode::Enter));
    let Some(AppAction::Submit {
        text,
        attachments,
        loaded_skills,
    }) = action
    else {
        panic!("expected attachment-only Submit action");
    };
    assert_eq!(text, "");
    assert_eq!(attachments.len(), 1);
    assert_eq!(loaded_skills, Vec::<String>::new());
    assert_eq!(app.pending_attachments(), []);

    let messages = app.submit_user_message(text, attachments);
    assert_eq!(messages.len(), 1);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::User("[image/png: diagram.png]".into())]
    );

    app.handle_paste(pdf.display().to_string());
    assert_eq!(app.pending_attachments().len(), 1);
    let Some(AppAction::Steer { message, mode }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected attachment-only Steer action while busy");
    };
    assert_eq!(mode, SteeringMode::Queue);
    assert_eq!(message.text, "");
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(app.pending_attachments(), []);

    app.replace_transcript_from_messages(messages);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::User("[image/png: diagram.png]".into())]
    );

    let big_png = dir.path().join("huge.png");
    let mut big_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    big_bytes.resize(2048, 0);
    std::fs::write(&big_png, big_bytes).expect("write oversized png");
    let before_count = app.pending_attachments().len();
    app.handle_paste(big_png.display().to_string());
    assert_eq!(app.pending_attachments().len(), before_count);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("failed to attach") && msg.contains("exceeds max size")
    ));
}

#[test]
fn chord_sequence_esc_esc_opens_rewind_within_timeout_and_expires_after() {
    let mut app = test_app();
    app.replace_transcript_from_messages(vec![
        Message::user("first turn"),
        Message::assistant("first reply"),
    ]);

    let t0 = std::time::Instant::now();
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t0), None);
    assert!(app.fullscreen().is_none());

    assert_eq!(
        app.handle_key_at(
            key(KeyCode::Esc),
            t0 + std::time::Duration::from_millis(200)
        ),
        None
    );
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));

    assert_eq!(
        app.handle_key_at(
            key(KeyCode::Esc),
            t0 + std::time::Duration::from_millis(210)
        ),
        None
    );
    assert!(app.fullscreen().is_none());

    let t1 = t0 + std::time::Duration::from_secs(2);
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t1), None);
    assert_eq!(
        app.handle_key_at(
            key(KeyCode::Esc),
            t1 + std::time::Duration::from_millis(600)
        ),
        None
    );
    assert!(app.fullscreen().is_none());
}

#[test]
fn chord_sequence_ctrl_x_ctrl_e_opens_editor_and_replays_mistyped_prefix() {
    let mut app = test_app();
    let t0 = std::time::Instant::now();

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert_eq!(
        app.handle_key_at(ctrl('e'), t0 + std::time::Duration::from_millis(100)),
        Some(AppAction::OpenEditor)
    );

    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t0), None);
    assert_eq!(
        app.handle_key_at(key('a'), t0 + std::time::Duration::from_millis(50)),
        None
    );
    assert_eq!(app.input(), "a");

    assert_eq!(app.handle_key_at(ctrl('x'), t0), None);
    assert_eq!(
        app.handle_key_at(ctrl('a'), t0 + std::time::Duration::from_millis(50)),
        None
    );
    assert_eq!(app.cursor(), 0);
}

#[test]
fn chord_sequence_trigger_esc_is_zero_latency_and_ctrl_c_fast_paths() {
    let mut app = test_app();
    let t0 = std::time::Instant::now();

    app.handle_key_at(key('/'), t0);
    assert!(app.active_trigger().is_some());

    app.handle_key_at(key(KeyCode::Esc), t0 + std::time::Duration::from_millis(10));
    assert!(app.active_trigger().is_none());

    app.handle_key_at(ctrl('x'), t0);
    app.handle_paste("zz".into());
    assert_eq!(
        app.handle_key_at(ctrl('e'), t0 + std::time::Duration::from_millis(10)),
        None,
        "Ctrl+E after paste should not complete Ctrl+X Ctrl+E"
    );

    app.handle_key_at(ctrl('x'), t0);
    assert_eq!(
        app.handle_key_at(ctrl('c'), t0 + std::time::Duration::from_millis(10)),
        None
    );
    assert_eq!(app.input(), "");
    assert_eq!(app.quit_confirm_hint(), None);
    assert_eq!(
        app.handle_key_at(ctrl('c'), t0 + std::time::Duration::from_millis(20)),
        None
    );
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+C again to exit"));
    assert_eq!(
        app.handle_key_at(ctrl('c'), t0 + std::time::Duration::from_millis(30)),
        Some(AppAction::Quit)
    );
    assert!(app.should_quit());
}

#[test]
fn page_scroll_step_adapts_to_viewport_height() {
    let mut app = test_app();
    assert_eq!(app.viewport_height(), 0);
    assert_eq!(app.page_scroll_step(), 5);

    for height in [1, 2, 3] {
        app.set_viewport_height(height);
        assert_eq!(app.viewport_height(), height);
        assert_eq!(app.page_scroll_step(), 1);
    }

    app.set_viewport_height(24);
    assert_eq!(app.viewport_height(), 24);
    assert_eq!(app.page_scroll_step(), 22);

    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll(), 22);
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll(), 44);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.scroll(), 22);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.scroll(), 0);
}

#[test]
fn esc_closes_overlay_and_trigger_before_dismissing_active_hint() {
    for busy in [false, true] {
        let mut app = test_app();
        app.hint_engine_mut()
            .push_dynamic("test.priority", "Esc precedence tip", 100);
        app.evaluate_hints();
        if busy {
            app.submit_user_message("working".into(), Vec::new());
        }
        assert_eq!(app.is_busy(), busy, "busy={busy}");
        assert!(app.active_hint().is_some(), "busy={busy}");

        app.open_palette();
        assert!(app.overlay().is_some(), "busy={busy}");
        assert_eq!(app.handle_key(key(KeyCode::Esc)), None, "busy={busy}");
        assert!(app.overlay().is_none(), "busy={busy}");
        assert!(app.active_hint().is_some(), "busy={busy}");
        assert_eq!(app.is_busy(), busy, "busy={busy}");

        type_text(&mut app, "/he");
        assert!(app.active_trigger().is_some(), "busy={busy}");
        assert_eq!(app.handle_key(key(KeyCode::Esc)), None, "busy={busy}");
        assert!(app.active_trigger().is_none(), "busy={busy}");
        assert!(app.active_hint().is_some(), "busy={busy}");
        assert_eq!(app.is_busy(), busy, "busy={busy}");

        assert_eq!(app.handle_key(key(KeyCode::Esc)), None, "busy={busy}");
        assert!(app.active_hint().is_none(), "busy={busy}");
        assert_eq!(app.is_busy(), busy, "busy={busy}");
    }
}

#[test]
fn esc_exact_dismiss_overlay_binding_dismisses_active_hint_while_busy() {
    let custom_toml = toml::toml! {
        "open-rewind" = "ctrl+r"
    };
    let cfg = crate::input::keymap::parse_keybindings_table(custom_toml)
        .expect("custom keybindings should parse");
    let keymap = crate::input::keymap::Keymap::from_config(&cfg).expect("custom keymap");
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::plain(KeyCode::Esc)]),
        KeyMatch::Exact(CommandId::DismissOverlay)
    );
    let mut app = test_app().with_keymap(keymap);
    app.hint_engine_mut()
        .push_dynamic("test.busy_exact", "Exact binding busy tip", 100);
    app.evaluate_hints();
    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    assert!(app.active_hint().is_some());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

    assert!(app.active_hint().is_none());
    assert!(app.is_busy());
}

#[test]
fn esc_cancels_queued_compact_before_dismissing_active_hint_while_busy() {
    let mut app = test_app();
    app.hint_engine_mut()
        .push_dynamic("test.queued_compact", "Queued compact tip", 100);
    app.evaluate_hints();
    app.submit_user_message("working".into(), Vec::new());
    app.set_input("/compact".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.pending_compact().is_some());
    assert!(app.active_hint().is_some());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.pending_compact().is_none());
    assert!(app.active_hint().is_some());
    assert!(app.is_busy());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.active_hint().is_none());
    assert!(app.is_busy());
}

#[test]
fn esc_during_manual_compaction_interrupts_before_dismissing_active_hint() {
    let mut app = test_app();
    app.hint_engine_mut()
        .push_dynamic("test.manual_compact", "Manual compact tip", 100);
    app.evaluate_hints();
    app.begin_manual_compaction();
    assert!(app.is_manual_compacting());
    assert!(app.active_hint().is_some());

    assert_eq!(
        app.handle_key(key(KeyCode::Esc)),
        Some(AppAction::InterruptTurn)
    );

    assert!(app.active_hint().is_some());
}

#[test]
fn disabled_hints_suppress_active_hint_on_done_and_paste() {
    let mut cfg = crate::style::config::TuiConfig::default();
    cfg.hints.enabled = false;
    let mut app = test_app().with_tui_config(cfg);

    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    assert!(app.active_hint().is_none());

    app.handle_paste("pasted text".into());
    assert!(app.active_hint().is_none());
}

#[test]
fn handle_paste_decodes_data_uri_image_into_pending_attachment() {
    let mut app = test_app();
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
    let b64 = STANDARD.encode(png_bytes);
    let uri = format!("data:image/png;base64,{b64}");

    app.handle_paste_with_remote(uri, false);

    assert_eq!(app.input(), "");
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(
        app.pending_attachments()[0].block,
        ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("pasted-image.png".into()),
            source: AttachmentSource::Base64 { data: b64 },
        }
    );

    let mut small_app = test_app().with_attachment_max_bytes(8);
    let big_uri = format!("data:image/png;base64,{}", "!".repeat(64));
    small_app.handle_paste_with_remote(big_uri, false);
    assert_eq!(small_app.input(), "");
    assert_eq!(small_app.pending_attachments(), []);
    let Some(TranscriptEntry::System(msg)) = small_app.entries().last() else {
        panic!("expected system notice for oversized data URI");
    };
    assert!(msg.contains("exceeds max attachment size"));

    let mut utf8_app = test_app();
    utf8_app.handle_paste_with_remote("你好 🎉".into(), false);
    assert_eq!(utf8_app.input(), "你好 🎉");

    let mut default_names = test_app();
    for (mime, expected_name) in [
        ("image/png", "clipboard.png"),
        ("image/jpeg", "clipboard.jpg"),
        ("image/webp", "clipboard.webp"),
        ("image/gif", "clipboard.gif"),
        ("application/pdf", "clipboard.bin"),
    ] {
        default_names.attach_bytes(b"1234", mime, None);
        assert!(
            default_names
                .pending_attachments()
                .last()
                .expect("staged")
                .label
                .contains(expected_name)
        );
    }

    let mut tiny = test_app().with_attachment_max_bytes(2);
    tiny.attach_bytes(b"1234", "image/png", None);
    assert_eq!(tiny.pending_attachments(), []);
    assert!(matches!(
        tiny.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("failed to attach image")
    ));
}

#[test]
fn handle_paste_warns_on_missing_local_media_path_in_remote_session() {
    let mut app = test_app();
    app.handle_paste_with_remote("/Users/alice/Desktop/screenshot.png".into(), true);

    assert_eq!(app.input(), "");
    assert_eq!(app.pending_attachments(), []);
    let Some(TranscriptEntry::System(msg)) = app.entries().last() else {
        panic!("expected system notice for missing remote media path");
    };
    assert!(msg.contains("data:image/...;base64,..."));
    assert!(msg.contains("scp"));
}

#[test]
fn paste_clipboard_keybindings_return_paste_clipboard_action() {
    let mut app = test_app();
    assert_eq!(app.handle_key(ctrl('v')), Some(AppAction::PasteClipboard));
    assert_eq!(app.handle_key(alt('v')), Some(AppAction::PasteClipboard));
    assert_eq!(
        app.handle_key(shift(KeyCode::Insert)),
        Some(AppAction::PasteClipboard)
    );
}

#[test]
fn ctrl_c_dismisses_fullscreen_overlays_and_triggers_in_priority_order() {
    let t0 = Instant::now();
    let (mut app, _store) = test_app_with_sessions([SessionSeed::new("s1").title("First")]);
    app = app
        .with_cwd("/work")
        .with_messages(vec![Message::user("turn 1"), Message::assistant("reply 1")]);

    app.set_expanded(false);
    type_text(&mut app, "/rewind");
    app.handle_key_at(key(KeyCode::Enter), t0);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));
    app.handle_key_at(ctrl('o'), t0);
    assert!(matches!(
        app.fullscreen(),
        Some(FullscreenMode::Rewind(state)) if state.expand.default_expanded()
    ));
    assert!(!app.expanded());
    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert!(app.fullscreen().is_none());
    assert!(!app.expanded());
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(!app.should_quit());

    type_text(&mut app, "/resume");
    app.handle_key_at(key(KeyCode::Enter), t0);
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Resume(_))));
    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert!(app.fullscreen().is_none());
    assert_eq!(app.quit_confirm_hint(), None);

    app.open_overlay(Overlay::confirm("Confirm?", "Proceed?"));
    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));
    assert_eq!(app.quit_confirm_hint(), None);

    app.handle_key_at(key('/'), t0);
    assert!(app.active_trigger().is_some());
    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert!(app.active_trigger().is_none());
    assert_eq!(app.input(), "/");
    assert_eq!(app.quit_confirm_hint(), None);
}

#[test]
fn ctrl_c_interrupts_busy_turn_clears_composer_and_double_presses_to_quit() {
    let t0 = Instant::now();
    let mut app = test_app();

    app.submit_user_message("run tool".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({ "command": "sleep 60" }),
        summary: None,
    });
    assert!(app.is_busy());
    assert!(app.needs_spinner());
    assert_eq!(
        app.handle_key_at(ctrl('c'), t0),
        Some(AppAction::InterruptTurn)
    );
    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(!app.is_busy());
    assert!(!app.needs_spinner());
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(!app.should_quit());
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Error(msg),
            ..
        } if id == "call_1" && msg == "Cancelled by user interrupt"
    )));
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Interrupted.".into()))
    );

    type_text(&mut app, "draft prompt");
    app.attach_bytes(b"img", "image/png", Some("shot.png".into()));
    assert_ne!(app.pending_attachments(), []);
    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert_eq!(app.input(), "");
    assert_eq!(app.pending_attachments(), []);
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(!app.should_quit());

    assert_eq!(
        app.handle_key_at(ctrl('c'), t0 + Duration::from_millis(100)),
        None
    );
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+C again to exit"));
    assert!(!app.should_quit());
    assert_eq!(
        app.handle_key_at(ctrl('c'), t0 + Duration::from_millis(200)),
        Some(AppAction::Quit)
    );
    assert!(app.should_quit());
    assert_eq!(app.quit_confirm_hint(), None);
}

#[test]
fn quit_confirm_rearms_on_window_expiry_and_cross_key_press() {
    let t0 = Instant::now();
    let mut app = test_app();

    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+C again to exit"));
    assert_eq!(app.handle_key_at(ctrl('c'), t0 + QUIT_CONFIRM_WINDOW), None);
    assert!(!app.should_quit());
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+C again to exit"));

    let t_rearm = t0 + QUIT_CONFIRM_WINDOW + Duration::from_millis(200);
    assert_eq!(app.handle_key_at(ctrl('d'), t_rearm), None);
    assert!(!app.should_quit());
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+D again to exit"));

    let t_reverse = t_rearm + Duration::from_millis(200);
    assert_eq!(app.handle_key_at(ctrl('c'), t_reverse), None);
    assert!(!app.should_quit());
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+C again to exit"));
}

#[test]
fn quit_confirm_clears_on_input_paste_or_mouse_and_ignores_busy_ctrl_d() {
    let t0 = Instant::now();
    let mut app = test_app();

    app.handle_key_at(ctrl('c'), t0);
    assert_eq!(
        app.handle_key_at(key('a'), t0 + Duration::from_millis(50)),
        None
    );
    assert_eq!(app.quit_confirm_hint(), None);

    app.set_input(String::new());
    app.handle_key_at(ctrl('d'), t0 + Duration::from_millis(100));
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+D again to exit"));
    app.handle_paste("hello".into());
    assert_eq!(app.quit_confirm_hint(), None);

    app.set_input(String::new());
    app.handle_key_at(ctrl('d'), t0 + Duration::from_millis(150));
    assert_eq!(app.quit_confirm_hint(), Some("Press Ctrl+D again to exit"));
    app.handle_mouse_at(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        },
        t0 + Duration::from_millis(160),
    );
    assert_eq!(app.quit_confirm_hint(), None);

    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    assert_eq!(
        app.handle_key_at(ctrl('d'), t0 + Duration::from_millis(200)),
        None
    );
    assert!(app.is_busy());
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(!app.should_quit());

    type_text(&mut app, "/quit");
    assert_eq!(
        app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(250)),
        Some(AppAction::Quit)
    );
    assert!(app.should_quit());
}

#[test]
fn ctrl_z_suspends_globally_including_overlay_fullscreen_and_busy() {
    let mut app = test_app();

    assert_eq!(app.handle_key(ctrl('c')), None);
    assert!(app.quit_confirm_hint().is_some());
    assert_eq!(app.handle_key(ctrl('z')), Some(AppAction::Suspend));
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(!app.should_quit());

    app.open_palette();
    assert!(app.overlay().is_some());
    assert_eq!(app.handle_key(ctrl('z')), Some(AppAction::Suspend));
    assert!(app.overlay().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());

    app.submit_user_message("turn 1".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("turn 1"), Message::assistant("reply 1")],
    });
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.fullscreen().is_some());
    assert_eq!(app.handle_key(ctrl('z')), Some(AppAction::Suspend));
    assert!(app.fullscreen().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.fullscreen().is_none());

    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    assert_eq!(app.handle_key(ctrl('z')), Some(AppAction::Suspend));
    assert!(app.is_busy());

    app.open_palette();
    type_text(&mut app, "suspend");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Suspend)
    );
    assert!(app.overlay().is_none());
}

#[test]
fn custom_exact_and_prefix_chord_executes_fallback_on_expiry_and_mismatch() {
    let custom_toml = toml::toml! {
        "toggle-expand" = "ctrl+g"
        "open-palette" = "ctrl+g ctrl+p"
    };
    let cfg = crate::input::keymap::parse_keybindings_table(custom_toml)
        .expect("custom keybindings should parse");
    let keymap = crate::input::keymap::Keymap::from_config(&cfg).expect("custom keymap");
    let mut app = test_app().with_keymap(keymap);

    let t0 = Instant::now();
    assert!(!app.expanded());

    assert_eq!(app.handle_key_at(ctrl('g'), t0), None);
    assert!(
        !app.expanded(),
        "shorter command waits while prefix chord is pending"
    );

    let after_timeout = t0 + Duration::from_millis(app.tui_config().input.chord_timeout_ms + 10);
    assert_eq!(app.handle_key_at(key('a'), after_timeout), None);
    assert!(
        app.expanded(),
        "expired ExactAndPrefix chord must execute its fallback command"
    );
    assert_eq!(app.input(), "a");

    let t1 = after_timeout + Duration::from_millis(10);
    assert_eq!(app.handle_key_at(ctrl('g'), t1), None);
    assert!(app.expanded());
    assert_eq!(
        app.handle_key_at(key('b'), t1 + Duration::from_millis(20)),
        None
    );
    assert!(
        !app.expanded(),
        "non-matching follow-up key must execute fallback before replaying the key"
    );
    assert_eq!(app.input(), "ab");

    let t2 = t1 + Duration::from_millis(50);
    assert_eq!(app.handle_key_at(ctrl('g'), t2), None);
    assert_eq!(
        app.handle_key_at(ctrl('p'), t2 + Duration::from_millis(20)),
        None
    );
    assert!(
        !app.expanded(),
        "completing the longer chord must not trigger the shorter fallback"
    );
    assert!(app.overlay().is_some());
}

#[test]
fn custom_exact_and_prefix_action_fallback_returns_without_replaying_followup_key() {
    let custom_toml = toml::toml! {
        "open-editor" = "ctrl+g"
        "open-palette" = "ctrl+g ctrl+p"
    };
    let cfg = crate::input::keymap::parse_keybindings_table(custom_toml)
        .expect("custom keybindings should parse");
    let keymap = crate::input::keymap::Keymap::from_config(&cfg).expect("custom keymap");
    let mut app = test_app().with_keymap(keymap);

    let t0 = Instant::now();
    assert_eq!(app.handle_key_at(ctrl('g'), t0), None);
    let after_timeout = t0 + Duration::from_millis(app.tui_config().input.chord_timeout_ms + 10);
    assert_eq!(
        app.handle_key_at(key('a'), after_timeout),
        Some(AppAction::OpenEditor),
        "expired fallback returning an AppAction must return immediately"
    );
    assert_eq!(
        app.input(),
        "",
        "follow-up key must not mutate composer state when expired fallback returned an action"
    );

    let t1 = after_timeout + Duration::from_millis(10);
    assert_eq!(app.handle_key_at(ctrl('g'), t1), None);
    assert_eq!(
        app.handle_key_at(key('b'), t1 + Duration::from_millis(20)),
        Some(AppAction::OpenEditor),
        "mismatched fallback returning an AppAction must return immediately"
    );
    assert_eq!(
        app.input(),
        "",
        "follow-up key must not be replayed when mismatch fallback returned an action"
    );
}
