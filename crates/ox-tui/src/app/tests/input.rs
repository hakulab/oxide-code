use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use indoc::indoc;
use ox_core::agent::{
    AgentEvent, AgentStopReason, CancellationToken, DetachHandle, SteeringMessage, SteeringMode,
    steering_channel,
};
use ox_core::client::StopReason;
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::{SessionSeed, TEST_MODEL};
use ratatui::layout::Rect;

use super::super::{
    App, AppAction, AppStatus, DETACH_CONFIRM_WINDOW, FullscreenMode, QUIT_CONFIRM_WINDOW,
    ToolCallStatus, TranscriptEntry, UserMessage,
};
use super::{alt, ctrl, key, shift, super_key, test_app, test_app_with_sessions, type_text};
use crate::hints::{
    HINT_ID_CLEAR_INPUT, HINT_ID_COLLAPSED_TOOLS, HINT_ID_LONG_INPUT, HINT_ID_SHELL_PREFIX,
    HINT_ID_TOOL_ERROR,
};
use crate::input::keymap::{CommandId, KeyChord, KeyMatch, KeySequence};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::render::hit_map::HitTarget;
use crate::style::config::{TuiConfig, resolve_tui_config};
use crate::test_support::{enqueue_bash_permission, spawn_subagent_event};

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
            content: vec![ContentBlock::Text {
                text: "é\n2".into(),
            }],
            loaded_skills: Vec::new(),
            display_content: None,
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
fn quit_command_confirms_when_busy_and_exits_immediately_when_idle() {
    let mut app = test_app();
    app.keymap_mut().bind(KeyChord::ctrl('q'), CommandId::Quit);
    type_text(&mut app, "draft");
    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    assert_eq!(app.handle_key(ctrl('q')), None);
    assert!(!app.should_quit());
    assert!(app.overlay().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Quit));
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
                content: vec![ContentBlock::Text {
                    text: prompt.into(),
                }],
                loaded_skills: Vec::new(),
                display_content: None,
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
                content: vec![ContentBlock::Text {
                    text: prompt.into(),
                }],
                loaded_skills: Vec::new(),
                display_content: None,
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
                content: vec![ContentBlock::Text {
                    text: prompt.into(),
                }],
                loaded_skills: Vec::new(),
                display_content: None,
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

    type_text(&mut app, "check image ");
    app.handle_paste(png.display().to_string());
    assert_eq!(app.input(), "check image [◫ Image #1: shot.png]");
    let Some(AppAction::Steer {
        message: msg1,
        mode,
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected queued Steer action with attachment");
    };
    assert_eq!(mode, SteeringMode::Queue);
    assert_eq!(msg1.content.len(), 2);
    assert_eq!(
        msg1.content[0],
        ContentBlock::Text {
            text: "check image ".into(),
        }
    );
    assert!(matches!(
        msg1.content[1],
        ContentBlock::Attachment {
            ref media_type,
            ref filename,
            ..
        } if media_type == "image/png" && filename.as_deref() == Some("shot.png")
    ));
    assert_eq!(app.input(), "");

    app.handle_paste(pdf.display().to_string());
    assert_eq!(app.input(), "[◫ PDF #2: notes.pdf]");
    let Some(AppAction::Steer {
        message: msg2,
        mode,
    }) = app.handle_key(ctrl(KeyCode::Enter))
    else {
        panic!("expected interrupt Steer action for attachment-only");
    };
    assert_eq!(mode, SteeringMode::Interrupt);
    assert_eq!(msg2.content.len(), 1);
    assert!(matches!(
        msg2.content[0],
        ContentBlock::Attachment {
            ref media_type,
            ref filename,
            ..
        } if media_type == "application/pdf" && filename.as_deref() == Some("notes.pdf")
    ));
    assert_eq!(app.input(), "");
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
    assert_eq!(app.input(), "[◫ PDF #2: notes.pdf]");
    assert_eq!(app.pending_steering().len(), 1);

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "check image");
    assert_eq!(app.pending_steering().len(), 1);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.input(), "[◫ PDF #2: notes.pdf]");

    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "");
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "check image [◫ Image #1: shot.png]");
    assert_eq!(app.cursor(), "check image [◫ Image #1: shot.png]".len());
    assert_eq!(app.pending_steering(), Vec::new());

    tx.send(msg1, SteeringMode::Queue).expect("re-queue msg1");
    assert!(tx.pop_last().is_some());
    drop(rx);
    app.set_input(String::new());
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "check image");
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "earlier prompt");
}

#[test]
fn attachment_numbering_preserves_parity_across_steering_recall_and_restore() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png_a = dir.path().join("a.png");
    let png_b = dir.path().join("b.png");
    let png_c = dir.path().join("c.png");
    std::fs::write(&png_a, b"\x89PNG\r\n\x1a\nfake").expect("write a.png");
    std::fs::write(&png_b, b"\x89PNG\r\n\x1a\nfake").expect("write b.png");
    std::fs::write(&png_c, b"\x89PNG\r\n\x1a\nfake").expect("write c.png");

    let mut app = test_app().with_attachment_max_bytes(1024);
    app.handle_paste(png_a.display().to_string());
    assert_eq!(app.input(), "[◫ Image #1: a.png]");
    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action");
    };
    app.submit_user_blocks(content);

    let (tx, _rx) = steering_channel();
    app.set_active_steering(Some(tx.clone()));

    app.handle_paste(png_b.display().to_string());
    assert_eq!(app.input(), "[◫ Image #2: b.png]");
    let Some(AppAction::Steer {
        message: msg_b,
        mode: mode_b,
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Steer action for b.png");
    };
    tx.send(msg_b.clone(), mode_b).expect("enqueue b.png");

    app.handle_paste(png_c.display().to_string());
    assert_eq!(app.input(), "[◫ Image #3: c.png]");
    let Some(AppAction::Steer {
        message: msg_c,
        mode: mode_c,
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Steer action for c.png");
    };
    tx.send(msg_c, mode_c).expect("enqueue c.png");

    // Recalling pops c.png while b.png stays queued, so c.png keeps #3.
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "[◫ Image #3: c.png]");
    assert_eq!(app.pending_steering().len(), 1);

    // Clearing the composer and finishing the turn restores b.png as #2.
    app.set_input(String::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    assert_eq!(app.input(), "[◫ Image #2: b.png]");

    // Daemon recall (`load_recalled_steering`) also reseeds against committed transcript.
    app.set_input(String::new());
    app.load_recalled_steering(msg_b);
    assert_eq!(app.input(), "[◫ Image #2: b.png]");
}

#[test]
fn backspace_deleted_chip_in_undo_stack_does_not_inflate_recall_or_restore_indices() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png_a = dir.path().join("a.png");
    let png_b = dir.path().join("b.png");
    let png_c = dir.path().join("c.png");
    let png_tmp = dir.path().join("tmp.png");
    std::fs::write(&png_a, b"\x89PNG\r\n\x1a\nfake").expect("write a.png");
    std::fs::write(&png_b, b"\x89PNG\r\n\x1a\nfake").expect("write b.png");
    std::fs::write(&png_c, b"\x89PNG\r\n\x1a\nfake").expect("write c.png");
    std::fs::write(&png_tmp, b"\x89PNG\r\n\x1a\nfake").expect("write tmp.png");

    let mut app = test_app().with_attachment_max_bytes(1024);
    app.handle_paste(png_a.display().to_string());
    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action");
    };
    app.submit_user_blocks(content);

    let (tx, _rx) = steering_channel();
    app.set_active_steering(Some(tx.clone()));

    app.handle_paste(png_b.display().to_string());
    let Some(AppAction::Steer {
        message: msg_b,
        mode: mode_b,
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Steer action for b.png");
    };
    tx.send(msg_b.clone(), mode_b).expect("enqueue b.png");

    app.handle_paste(png_c.display().to_string());
    let Some(AppAction::Steer {
        message: msg_c,
        mode: mode_c,
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Steer action for c.png");
    };
    tx.send(msg_c, mode_c).expect("enqueue c.png");

    // Insert a draft chip and delete it with Backspace so it stays in `undo_stack`, then recall.
    app.handle_paste(png_tmp.display().to_string());
    assert_eq!(app.input(), "[◫ Image #4: tmp.png]");
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "");
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.input(), "[◫ Image #3: c.png]");

    // Delete the recalled chip with Backspace so it stays in `undo_stack`, then finish the turn.
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "");
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    assert_eq!(app.input(), "[◫ Image #2: b.png]");

    // Delete the restored chip with Backspace so it stays in `undo_stack`, then run daemon recall.
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "");
    app.load_recalled_steering(msg_b);
    assert_eq!(app.input(), "[◫ Image #2: b.png]");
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
    assert_eq!(app.input(), "see: [◫ File #1: pasted-1.txt]");

    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "see: ");

    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "see: [◫ File #2: pasted-2.txt]");
    assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    assert_eq!(app.cursor(), "see: ".len());
    assert_eq!(app.handle_key(key(KeyCode::Delete)), None);
    assert_eq!(app.input(), "see: ");

    app.open_palette();
    app.handle_paste("ignored while overlay open".into());
    assert_eq!(app.input(), "see: ");
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "see: [◫ File #3: pasted-3.txt]");
    let Some(AppAction::Submit {
        content,
        loaded_skills,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Submit action");
    };
    assert_eq!(loaded_skills, Vec::<String>::new());
    assert_eq!(
        content,
        vec![
            ContentBlock::Text {
                text: "see: ".into(),
            },
            ox_core::attachments::attachment_from_bytes(
                expected_expanded.as_bytes(),
                "text/plain",
                Some("pasted-3.txt".into()),
                app.attachment_max_bytes(),
            )
            .expect("expected text attachment"),
        ]
    );
    assert_eq!(app.history(), &["see:"]);
    assert_eq!(app.input(), "");

    app.handle_paste(long_paste);
    assert_eq!(app.input(), "[◫ File #4: pasted-4.txt]");
    app.set_input(String::new());
    assert_eq!(app.input(), "");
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
    assert_eq!(app.input(), "prefix [◫ File #1: pasted-1.txt]");

    assert_eq!(app.handle_key(ctrl('c')), None);
    assert_eq!(app.input(), "");

    assert_eq!(app.handle_key(ctrl('_')), None);
    assert_eq!(app.input(), "prefix [◫ File #1: pasted-1.txt]");

    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            content: vec![
                ContentBlock::Text {
                    text: "prefix ".into(),
                },
                ox_core::attachments::attachment_from_bytes(
                    long_paste.as_bytes(),
                    "text/plain",
                    Some("pasted-1.txt".into()),
                    app.attachment_max_bytes(),
                )
                .expect("expected text attachment"),
            ],
            loaded_skills: Vec::new(),
            display_content: None,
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
    assert_eq!(app.input(), "[◫ File #1: pasted-1.txt]");

    assert_eq!(app.handle_key(ctrl('u')), None);
    assert_eq!(app.input(), "");

    type_text(&mut app, "other message");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            content: vec![ContentBlock::Text {
                text: "other message".into(),
            }],
            loaded_skills: Vec::new(),
            display_content: None,
        })
    );

    assert_eq!(app.handle_key(ctrl('y')), None);
    assert_eq!(app.input(), "[◫ File #1: pasted-1.txt]");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            content: vec![
                ox_core::attachments::attachment_from_bytes(
                    long_paste.as_bytes(),
                    "text/plain",
                    Some("pasted-1.txt".into()),
                    app.attachment_max_bytes(),
                )
                .expect("expected text attachment"),
            ],
            loaded_skills: Vec::new(),
            display_content: None,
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
    assert_eq!(
        app.input(),
        "[◫ Image #1: diagram.png] [◫ PDF #2: spec.pdf]"
    );

    assert_eq!(app.handle_key(ctrl('d')), None);
    assert!(!app.should_quit());

    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "[◫ Image #1: diagram.png] ");

    let action = app.handle_key(key(KeyCode::Enter));
    let Some(AppAction::Submit {
        content,
        loaded_skills,
        ..
    }) = action
    else {
        panic!("expected attachment-only Submit action");
    };
    assert_eq!(content.len(), 1);
    assert_eq!(loaded_skills, Vec::<String>::new());
    assert_eq!(app.input(), "");

    let messages = app.submit_user_blocks(content.clone());
    assert_eq!(messages.len(), 1);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::User(UserMessage::from_blocks(&content))]
    );
    assert_eq!(
        match &app.entries()[0] {
            TranscriptEntry::User(msg) => msg.plain_text(),
            other => panic!("expected user entry, got {other:?}"),
        },
        "[Image #1: diagram.png]"
    );

    app.handle_paste(pdf.display().to_string());
    assert_eq!(app.input(), "[◫ PDF #2: spec.pdf]");
    let Some(AppAction::Steer { message, mode }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected attachment-only Steer action while busy");
    };
    assert_eq!(mode, SteeringMode::Queue);
    assert_eq!(message.content.len(), 1);
    assert!(matches!(
        message.content[0],
        ContentBlock::Attachment {
            ref media_type,
            ref filename,
            ..
        } if media_type == "application/pdf" && filename.as_deref() == Some("spec.pdf")
    ));
    assert_eq!(app.input(), "");

    app.replace_transcript_from_messages(messages);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::User(UserMessage::from_blocks(&content))]
    );

    let big_png = dir.path().join("huge.png");
    let mut big_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    big_bytes.resize(2048, 0);
    std::fs::write(&big_png, big_bytes).expect("write oversized png");
    let before_input = app.input().to_owned();
    app.handle_paste(big_png.display().to_string());
    assert_eq!(app.input(), before_input);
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
fn shell_and_expand_actions_retire_matching_builtin_hints() {
    let mut shell_app = test_app_no_hint_cooldown();
    shell_app.submit_user_message("turn one".into(), Vec::new());
    shell_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("turn one")],
    });
    assert_eq!(
        shell_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_SHELL_PREFIX)
    );
    type_text(&mut shell_app, "!");
    assert_eq!(shell_app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        shell_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_SHELL_PREFIX)
    );
    type_text(&mut shell_app, "echo hi");
    assert_eq!(
        shell_app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: "echo hi".to_owned(),
            inject: true,
        })
    );
    assert!(shell_app.active_hint().is_none());
    shell_app.evaluate_hints();
    assert!(shell_app.active_hint().is_none());

    let mut expand_app = test_app_no_hint_cooldown();
    expand_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    expand_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    expand_app.evaluate_hints();
    assert_eq!(
        expand_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_COLLAPSED_TOOLS)
    );
    assert_eq!(expand_app.handle_key(ctrl('o')), None);
    assert!(expand_app.active_hint().is_none());
    assert_eq!(expand_app.handle_key(ctrl('o')), None);
    expand_app.evaluate_hints();
    assert!(expand_app.active_hint().is_none());

    let mut click_expand_app = test_app_no_hint_cooldown();
    click_expand_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_2".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    click_expand_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_2".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    click_expand_app.evaluate_hints();
    assert_eq!(
        click_expand_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_COLLAPSED_TOOLS)
    );
    {
        let mut hits = click_expand_app.hit_map().borrow_mut();
        hits.clear();
        hits.push(Rect::new(0, 0, 10, 1), HitTarget::TranscriptToggleEntry(0));
    }
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    let up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        ..down
    };
    assert_eq!(click_expand_app.handle_mouse(down), None);
    assert_eq!(click_expand_app.handle_mouse(up), None);
    assert!(click_expand_app.active_hint().is_none());
    assert_eq!(click_expand_app.handle_mouse(down), None);
    assert_eq!(click_expand_app.handle_mouse(up), None);
    click_expand_app.evaluate_hints();
    assert!(click_expand_app.active_hint().is_none());
}

#[test]
fn rewind_actions_retire_tool_error_hint() {
    let mut slash_rewind_app = test_app_no_hint_cooldown();
    let messages = slash_rewind_app.submit_user_message("turn one".into(), Vec::new());
    slash_rewind_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_err".into(),
        name: "bash".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    slash_rewind_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_err".into(),
        name: "bash".into(),
        content: "boom".into(),
        is_error: true,
        display: None,
    });
    slash_rewind_app.set_expanded(true);
    slash_rewind_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages,
    });
    assert_eq!(
        slash_rewind_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_TOOL_ERROR)
    );
    type_text(&mut slash_rewind_app, "/rewind");
    assert_eq!(slash_rewind_app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        slash_rewind_app.fullscreen(),
        Some(FullscreenMode::Rewind(_))
    ));
    assert!(slash_rewind_app.active_hint().is_none());
    slash_rewind_app.evaluate_hints();
    assert_eq!(
        slash_rewind_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_SHELL_PREFIX)
    );

    let mut esc_rewind_app = test_app_no_hint_cooldown();
    let messages = esc_rewind_app.submit_user_message("turn one".into(), Vec::new());
    esc_rewind_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages,
    });
    let now = Instant::now();
    assert_eq!(esc_rewind_app.handle_key_at(key(KeyCode::Esc), now), None);
    assert_eq!(
        esc_rewind_app.handle_key_at(key(KeyCode::Esc), now + Duration::from_millis(50)),
        None
    );
    assert!(matches!(
        esc_rewind_app.fullscreen(),
        Some(FullscreenMode::Rewind(_))
    ));
    assert_eq!(
        esc_rewind_app.handle_key_at(key(KeyCode::Esc), now + Duration::from_millis(100)),
        None
    );
    esc_rewind_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_err".into(),
        name: "bash".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    esc_rewind_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_err".into(),
        name: "bash".into(),
        content: "boom".into(),
        is_error: true,
        display: None,
    });
    esc_rewind_app.set_expanded(true);
    esc_rewind_app.evaluate_hints();
    assert!(esc_rewind_app.active_hint().is_none());
}

#[test]
fn editor_action_retires_long_input_hint() {
    let mut editor_app = test_app_no_hint_cooldown();
    let long_paste = "x".repeat(editor_app.tui_config().input.paste.fold_chars + 10);
    editor_app.handle_paste(long_paste);
    assert!(editor_app.active_hint().is_none());
    let long_inline = "y".repeat(editor_app.tui_config().input.paste.fold_chars + 10);
    editor_app.set_input(long_inline);
    editor_app.evaluate_hints();
    assert_eq!(
        editor_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_LONG_INPUT)
    );
    editor_app.submit_user_message("busy".into(), Vec::new());
    assert_eq!(editor_app.handle_key(ctrl('g')), None);
    assert_eq!(
        editor_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_LONG_INPUT)
    );
    editor_app.interrupt_active_turn();
    assert_eq!(
        editor_app.handle_key(ctrl('g')),
        Some(AppAction::OpenEditor)
    );
    assert!(editor_app.active_hint().is_none());
    editor_app.evaluate_hints();
    assert_eq!(
        editor_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_SHELL_PREFIX)
    );
}

#[test]
fn partial_line_kill_hint_fires_on_multiline_kill_with_active_keybinding() {
    let mut kill_start_app = test_app_no_hint_cooldown();
    kill_start_app.set_input("line1\nline2".to_owned());
    kill_start_app.handle_key(ctrl('u'));
    assert_eq!(kill_start_app.input(), "line1\n");
    assert_eq!(
        kill_start_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_CLEAR_INPUT)
    );
    assert_eq!(
        kill_start_app.active_hint().map(|h| h.text.as_str()),
        Some("Press Alt+U to clear the entire input")
    );

    let mut kill_end_app = test_app_no_hint_cooldown();
    kill_end_app.set_input("line1\nline2".to_owned());
    kill_end_app.handle_key(key(KeyCode::Home));
    kill_end_app.handle_key(ctrl('k'));
    assert_eq!(kill_end_app.input(), "line1\n");
    assert_eq!(
        kill_end_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_CLEAR_INPUT)
    );
    assert_eq!(
        kill_end_app.active_hint().map(|h| h.text.as_str()),
        Some("Press Alt+U to clear the entire input")
    );

    let rebound_table = toml::toml! {
        "clear-input" = "ctrl+shift+u"
    };
    let rebound_cfg = crate::input::keymap::parse_keybindings_table(rebound_table)
        .expect("rebound clear-input keybinding should parse");
    let rebound_keymap =
        crate::input::keymap::Keymap::from_config(&rebound_cfg).expect("rebound keymap");
    let mut rebound_app = test_app_no_hint_cooldown().with_keymap(rebound_keymap);
    rebound_app.set_input("line1\nline2".to_owned());
    rebound_app.handle_key(ctrl('u'));
    assert_eq!(
        rebound_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_CLEAR_INPUT)
    );
    assert_eq!(
        rebound_app.active_hint().map(|h| h.text.as_str()),
        Some("Press Ctrl+Shift+U to clear the entire input")
    );

    let unbound_table = toml::toml! {
        "clear-input" = []
    };
    let unbound_cfg = crate::input::keymap::parse_keybindings_table(unbound_table)
        .expect("unbound clear-input keybinding should parse");
    let unbound_keymap =
        crate::input::keymap::Keymap::from_config(&unbound_cfg).expect("unbound keymap");
    let mut unbound_app = test_app_no_hint_cooldown().with_keymap(unbound_keymap);
    unbound_app
        .hint_engine_mut()
        .push_dynamic("plugin.unrelated", "Unrelated plugin hint", 10);
    unbound_app.set_input("line1\nline2".to_owned());
    unbound_app.handle_key(ctrl('u'));
    assert_eq!(unbound_app.input(), "line1\n");
    assert!(unbound_app.active_hint().is_none());
}

#[test]
fn partial_line_kill_hint_skips_single_line_empty_and_noop_kills() {
    let mut single_u = test_app_no_hint_cooldown();
    single_u.set_input("hello world".to_owned());
    single_u.handle_key(ctrl('u'));
    assert_eq!(single_u.input(), "");
    assert!(single_u.active_hint().is_none());

    let mut single_mid_u = test_app_no_hint_cooldown();
    single_mid_u.set_input("hello world".to_owned());
    for _ in 0..5 {
        single_mid_u.handle_key(key(KeyCode::Left));
    }
    single_mid_u.handle_key(ctrl('u'));
    assert_eq!(single_mid_u.input(), "world");
    assert!(single_mid_u.active_hint().is_none());

    let mut single_k = test_app_no_hint_cooldown();
    single_k.set_input("hello world".to_owned());
    single_k.handle_key(ctrl('a'));
    single_k.handle_key(ctrl('k'));
    assert_eq!(single_k.input(), "");
    assert!(single_k.active_hint().is_none());

    let mut empty_multiline = test_app_no_hint_cooldown();
    empty_multiline.set_input("\n".to_owned());
    empty_multiline.handle_key(key(KeyCode::Left));
    empty_multiline.handle_key(ctrl('k'));
    assert_eq!(empty_multiline.input(), "");
    assert!(empty_multiline.active_hint().is_none());

    let mut noop_multiline = test_app_no_hint_cooldown();
    noop_multiline.set_input("line1\n".to_owned());
    noop_multiline.handle_key(ctrl('u'));
    assert_eq!(noop_multiline.input(), "line1\n");
    assert!(noop_multiline.active_hint().is_none());
}

#[test]
fn clear_input_action_retires_partial_line_kill_hint() {
    let mut app = test_app_no_hint_cooldown();
    app.set_input("line1\nline2".to_owned());
    app.handle_key(ctrl('u'));
    assert_eq!(
        app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_CLEAR_INPUT)
    );

    app.handle_key(alt('u'));
    assert_eq!(app.input(), "");
    assert!(app.active_hint().is_none());

    app.hint_engine_mut()
        .push_dynamic("plugin.unrelated", "Unrelated plugin hint", 10);
    app.set_input("again1\nagain2".to_owned());
    app.handle_key(ctrl('u'));
    assert_eq!(app.input(), "again1\n");
    assert!(app.active_hint().is_none());

    let mut side_chat_app = test_app_no_hint_cooldown();
    side_chat_app.set_input("line1\nline2".to_owned());
    side_chat_app.handle_key(ctrl('u'));
    assert_eq!(
        side_chat_app.active_hint().map(|h| h.id.as_str()),
        Some(HINT_ID_CLEAR_INPUT)
    );

    side_chat_app.open_side_chat(None, "Clear test".into(), Vec::new(), 0);
    type_text(&mut side_chat_app, "draft");
    side_chat_app.handle_key(alt('u'));
    assert!(side_chat_app.active_hint().is_none());

    side_chat_app.close_side_chat();
    side_chat_app.set_input("again1\nagain2".to_owned());
    side_chat_app.handle_key(ctrl('u'));
    assert_eq!(side_chat_app.input(), "again1\n");
    assert!(side_chat_app.active_hint().is_none());
}

#[test]
fn handle_paste_decodes_data_uri_image_into_inline_attachment() {
    let mut app = test_app();
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
    let b64 = STANDARD.encode(png_bytes);
    let uri = format!("data:image/png;base64,{b64}");

    app.handle_paste_with_remote(uri, false);

    assert_eq!(app.input(), "[◫ Image #1: pasted-image.png]");
    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action for data URI image");
    };
    assert_eq!(
        content,
        vec![ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("pasted-image.png".into()),
            source: AttachmentSource::Base64 { data: b64 },
        }]
    );

    let mut small_app = test_app().with_attachment_max_bytes(8);
    let big_uri = format!("data:image/png;base64,{}", "!".repeat(64));
    small_app.handle_paste_with_remote(big_uri, false);
    assert_eq!(small_app.input(), "");
    let Some(TranscriptEntry::System(msg)) = small_app.entries().last() else {
        panic!("expected system notice for oversized data URI");
    };
    assert!(msg.contains("exceeds max attachment size"));

    let mut utf8_app = test_app();
    utf8_app.handle_paste_with_remote("你好 🎉".into(), false);
    assert_eq!(utf8_app.input(), "你好 🎉");

    let mut default_names = test_app();
    for (mime, expected_token) in [
        ("image/png", "[◫ Image #1: clipboard.png]"),
        ("image/jpeg", "[◫ Image #2: clipboard.jpg]"),
        ("image/webp", "[◫ Image #3: clipboard.webp]"),
        ("image/gif", "[◫ Image #4: clipboard.gif]"),
        ("application/pdf", "[◫ PDF #5: clipboard.bin]"),
    ] {
        default_names.attach_bytes(b"1234", mime, None);
        let input = default_names.input();
        assert!(
            input.ends_with(expected_token),
            "expected `{expected_token}` in `{input}`"
        );
    }

    let mut tiny = test_app().with_attachment_max_bytes(2);
    tiny.attach_bytes(b"1234", "image/png", None);
    assert_eq!(tiny.input(), "");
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

    type_text(&mut app, "draft prompt ");
    app.attach_bytes(b"img", "image/png", Some("shot.png".into()));
    assert_eq!(app.input(), "draft prompt [◫ Image #1: shot.png]");
    assert_eq!(app.handle_key_at(ctrl('c'), t0), None);
    assert_eq!(app.input(), "");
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
    app.handle_mouse_at(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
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
        None
    );
    assert!(!app.should_quit());
    assert!(app.overlay().is_some());
    assert_eq!(
        app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(300)),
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
fn custom_exact_and_prefix_action_fallback_replays_followup_key_and_queues_second_action() {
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
    let expected_expiry = t0 + Duration::from_millis(app.tui_config().input.chord_timeout_ms);
    assert_eq!(
        app.next_transient_expiry(t0),
        Some(expected_expiry),
        "ExactAndPrefix pending chord must register in next_transient_expiry"
    );

    let after_timeout = expected_expiry + Duration::from_millis(10);
    assert_eq!(
        app.handle_key_at(key('a'), after_timeout),
        Some(AppAction::OpenEditor),
        "expired fallback returning an AppAction must execute"
    );
    assert_eq!(
        app.input(),
        "a",
        "follow-up key must still be dispatched after expired fallback"
    );

    let t1 = after_timeout + Duration::from_millis(10);
    assert_eq!(app.handle_key_at(ctrl('g'), t1), None);
    assert_eq!(
        app.handle_key_at(key('b'), t1 + Duration::from_millis(20)),
        Some(AppAction::OpenEditor),
        "mismatched fallback returning an AppAction must execute"
    );
    assert_eq!(
        app.input(),
        "ab",
        "non-matching follow-up key must not be swallowed when fallback returns an action"
    );

    let t2 = t1 + Duration::from_millis(50);
    assert_eq!(app.handle_key_at(ctrl('g'), t2), None);
    assert_eq!(
        app.handle_key_at(key(KeyCode::Enter), t2 + Duration::from_millis(20)),
        Some(AppAction::OpenEditor),
        "fallback action must return first when follow-up also produces an action"
    );
    assert!(
        matches!(app.take_pending_action(), Some(AppAction::Submit { .. })),
        "follow-up action must be queued rather than dropped"
    );

    let t3 = t2 + Duration::from_millis(50);
    assert_eq!(app.handle_key_at(ctrl('g'), t3), None);
    let expire_at = t3 + Duration::from_millis(app.tui_config().input.chord_timeout_ms + 10);
    assert!(app.expire_transients(expire_at));
    assert_eq!(
        app.take_pending_action(),
        Some(AppAction::OpenEditor),
        "expire_transients must execute ExactAndPrefix fallback and queue its action"
    );

    // An async overlay arriving before expiry suppresses the stale composer fallback.
    let t4 = expire_at + Duration::from_millis(50);
    assert_eq!(app.handle_key_at(ctrl('g'), t4), None);
    let _rx = crate::test_support::enqueue_permission(
        &mut app,
        "bash",
        serde_json::json!({ "command": "ls" }),
    );
    let expire_overlay = t4 + Duration::from_millis(app.tui_config().input.chord_timeout_ms + 10);
    assert!(app.expire_transients(expire_overlay));
    assert_eq!(
        app.take_pending_action(),
        None,
        "expired composer chord fallback must not fire while a permission overlay is active"
    );
}

#[test]
fn inline_attachment_inserts_at_cursor_and_submits_interleaved_blocks() {
    let mut app = test_app();
    type_text(&mut app, "Compare  with the logs");
    for _ in 0.." with the logs".len() {
        assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    }

    app.attach_bytes(b"png-bytes", "image/png", Some("diagram.png".into()));

    assert_eq!(
        app.input(),
        "Compare [◫ Image #1: diagram.png] with the logs"
    );
    assert_eq!(app.cursor(), "Compare [◫ Image #1: diagram.png]".len());

    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action");
    };
    assert_eq!(content.len(), 3);
    assert_eq!(
        content[0],
        ContentBlock::Text {
            text: "Compare ".into(),
        }
    );
    assert!(matches!(
        content[1],
        ContentBlock::Attachment {
            ref media_type,
            ref filename,
            ..
        } if media_type == "image/png" && filename.as_deref() == Some("diagram.png")
    ));
    assert_eq!(
        content[2],
        ContentBlock::Text {
            text: " with the logs".into(),
        }
    );
}

#[test]
fn multi_file_paste_inserts_inline_in_single_undo_step() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("first.png");
    let pdf = dir.path().join("second.pdf");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write pdf");

    let mut app = test_app().with_attachment_max_bytes(1024);
    type_text(&mut app, "see ");
    let png_path = png.display();
    let pdf_path = pdf.display();
    app.handle_paste(format!("{png_path} {pdf_path}"));
    assert_eq!(
        app.input(),
        "see [◫ Image #1: first.png] [◫ PDF #2: second.pdf]"
    );

    assert_eq!(app.handle_key(ctrl('_')), None);
    assert_eq!(app.input(), "see ");

    assert_eq!(app.handle_key(super_key(shift('Z'))), None);
    assert_eq!(
        app.input(),
        "see [◫ Image #1: first.png] [◫ PDF #2: second.pdf]"
    );

    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action after redo");
    };
    assert_eq!(content.len(), 3);
    assert_eq!(
        content[0],
        ContentBlock::Text {
            text: "see ".into(),
        }
    );
    assert!(matches!(
        content[1],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("first.png")
    ));
    assert!(matches!(
        content[2],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("second.pdf")
    ));
}

#[test]
fn token_aware_cursor_navigation_and_deletion_work_across_attachment_and_paste_tokens() {
    let mut app = test_app();
    let long_paste = (1..=10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    type_text(&mut app, "ab ");
    app.attach_bytes(b"img", "image/png", Some("shot.png".into()));
    type_text(&mut app, " ");
    app.handle_paste(long_paste.clone());
    type_text(&mut app, " cd");
    let full = "ab [◫ Image #1: shot.png] [◫ File #2: pasted-1.txt] cd";
    assert_eq!(app.input(), full);

    let paste_start = "ab [◫ Image #1: shot.png] ".len();
    let paste_end = paste_start + "[◫ File #2: pasted-1.txt]".len();
    let att_start = "ab ".len();
    let att_end = att_start + "[◫ Image #1: shot.png]".len();

    for _ in 0..3 {
        app.handle_key(key(KeyCode::Left));
    }
    assert_eq!(app.cursor(), paste_end);

    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.cursor(), paste_start);

    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.cursor(), paste_end);

    app.execute_input_command(CommandId::MoveWordLeft);
    assert_eq!(app.cursor(), paste_start);
    app.execute_input_command(CommandId::MoveWordLeft);
    assert_eq!(app.cursor(), att_start);
    app.execute_input_command(CommandId::MoveWordRight);
    assert_eq!(app.cursor(), att_end);
    app.execute_input_command(CommandId::MoveWordRight);
    assert_eq!(app.cursor(), paste_end);

    app.execute_input_command(CommandId::KillWordLeft);
    assert_eq!(app.input(), "ab [◫ Image #1: shot.png]  cd");
    app.execute_input_command(CommandId::Yank);
    assert_eq!(app.input(), full);

    app.execute_input_command(CommandId::MoveCursorHome);
    app.execute_input_command(CommandId::MoveWordRight);
    assert_eq!(app.cursor(), "ab".len());
    app.execute_input_command(CommandId::KillWordRight);
    assert_eq!(app.input(), "ab [◫ File #2: pasted-1.txt] cd");
    app.execute_input_command(CommandId::Yank);
    assert_eq!(app.input(), full);

    app.execute_input_command(CommandId::MoveCursorHome);
    app.handle_key(shift(KeyCode::Enter));
    app.handle_key(key(KeyCode::Up));
    type_text(&mut app, "012345678");
    assert_eq!(app.cursor(), 9);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.cursor(), "012345678\nab ".len());

    app.handle_key(key(KeyCode::Delete));
    assert_eq!(app.input(), "012345678\nab  [◫ File #2: pasted-1.txt] cd");
    app.execute_input_command(CommandId::Undo);
    assert_eq!(
        app.input(),
        "012345678\nab [◫ Image #1: shot.png] [◫ File #2: pasted-1.txt] cd"
    );
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.input(), "012345678\nab  [◫ File #2: pasted-1.txt] cd");
}

#[test]
fn killed_attachment_token_survives_other_submit_and_resolves_after_yank() {
    let mut app = test_app();
    app.attach_bytes(b"img-bytes", "image/png", Some("shot.png".into()));
    assert_eq!(app.input(), "[◫ Image #1: shot.png]");

    app.handle_key(ctrl('u'));
    assert_eq!(app.input(), "");

    type_text(&mut app, "unrelated prompt");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            content: vec![ContentBlock::Text {
                text: "unrelated prompt".into(),
            }],
            loaded_skills: Vec::new(),
            display_content: None,
        })
    );

    app.handle_key(ctrl('y'));
    assert_eq!(app.input(), "[◫ Image #1: shot.png]");
    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action after yanking attachment token");
    };
    assert_eq!(content.len(), 1);
    assert!(matches!(
        content[0],
        ContentBlock::Attachment {
            ref media_type,
            ref filename,
            ..
        } if media_type == "image/png" && filename.as_deref() == Some("shot.png")
    ));
}

#[test]
fn history_browsing_preserves_draft_attachments_across_up_and_down() {
    let mut app = test_app();
    type_text(&mut app, "previous prompt");
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit { .. })
    ));

    type_text(&mut app, "check ");
    app.attach_bytes(b"img", "image/png", Some("draft.png".into()));
    assert_eq!(app.input(), "check [◫ Image #1: draft.png]");

    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "previous prompt");
    app.handle_key(ctrl('n'));
    assert_eq!(app.input(), "check [◫ Image #1: draft.png]");

    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action");
    };
    assert_eq!(content.len(), 2);
    assert_eq!(
        content[0],
        ContentBlock::Text {
            text: "check ".into(),
        }
    );
    assert!(matches!(
        content[1],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("draft.png")
    ));
}

#[test]
fn editor_round_trip_keeps_moved_attachments_prunes_removed_and_expands_pastes() {
    let mut app = test_app();
    let long_paste = (1..=10)
        .map(|i| format!("log {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    type_text(&mut app, "before ");
    app.attach_bytes(b"img-a", "image/png", Some("keep.png".into()));
    type_text(&mut app, " ");
    app.attach_bytes(b"img-b", "image/png", Some("drop.png".into()));
    type_text(&mut app, " ");
    app.handle_paste(long_paste.clone());

    let exported = app.input().to_owned();
    assert_eq!(
        exported,
        "before [◫ Image #1: keep.png] [◫ Image #2: drop.png] [◫ File #3: pasted-1.txt]"
    );

    app.set_input(format!("{long_paste} after [◫ Image #1: keep.png]"));

    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action");
    };
    assert_eq!(content.len(), 2);
    assert_eq!(
        content[0],
        ContentBlock::Text {
            text: format!("{long_paste} after "),
        }
    );
    assert!(matches!(
        content[1],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("keep.png")
    ));

    type_text(&mut app, "[◫ Image #2: drop.png]");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            content: vec![ContentBlock::Text {
                text: "[◫ Image #2: drop.png]".into(),
            }],
            loaded_skills: Vec::new(),
            display_content: None,
        })
    );
}

#[test]
fn inline_skill_expansion_deduplicates_across_text_blocks_and_ignores_attachment_filenames() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    crate::test_support::write_test_skill(
        temp.path(),
        "review",
        indoc! {"
            ---
            name: review
            description: Review changes
            ---

            Review body.
        "},
    );
    crate::test_support::write_test_skill(
        temp.path(),
        "decoy",
        indoc! {"
            ---
            name: decoy
            description: Should not trigger from attachment filename
            ---

            Decoy body.
        "},
    );

    let skills = std::sync::Arc::new(ox_core::skills::SkillRegistry::discover(&[temp
        .path()
        .to_path_buf()]));
    let mut app = test_app().with_skills(&skills);

    type_text(&mut app, "please $review ");
    app.attach_bytes(b"img", "image/png", Some("$decoy.png".into()));
    type_text(&mut app, " and $review again");

    let Some(AppAction::Submit {
        content,
        loaded_skills,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Submit action");
    };
    assert_eq!(loaded_skills, vec!["review"]);
    assert_eq!(content.len(), 3);
    let ContentBlock::Text { text: first_text } = &content[0] else {
        panic!("expected combined skill and leading text block at index 0");
    };
    assert_eq!(first_text.matches(r#"<skill name="review">"#).count(), 1);
    assert!(!first_text.contains("decoy"));
    assert!(first_text.ends_with("\n\nplease $review "));
    assert!(matches!(
        content[1],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("$decoy.png")
    ));
    assert_eq!(
        content[2],
        ContentBlock::Text {
            text: " and $review again".into(),
        }
    );

    app.attach_bytes(b"img", "image/png", Some("first.png".into()));
    type_text(&mut app, " run $review");
    let Some(AppAction::Submit {
        content: att_first,
        loaded_skills: att_first_skills,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected attachment-first Submit action");
    };
    assert_eq!(att_first_skills, vec!["review"]);
    assert_eq!(att_first.len(), 3);
    let ContentBlock::Text { text: skill_block } = &att_first[0] else {
        panic!("expected prepended skill block at index 0");
    };
    assert_eq!(skill_block.matches(r#"<skill name="review">"#).count(), 1);
    assert!(skill_block.contains("Review body."));
    assert!(matches!(
        att_first[1],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("first.png")
    ));
    assert_eq!(
        att_first[2],
        ContentBlock::Text {
            text: " run $review".into(),
        }
    );
}

#[test]
fn refresh_trigger_ignores_trigger_prefix_inside_inline_attachment_token() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("create src");
    std::fs::write(temp.path().join("src/[id].tsx"), "export default null;")
        .expect("write [id].tsx");
    let mut app = test_app().with_cwd(temp.path().to_string_lossy());

    app.attach_bytes(b"img", "image/png", Some("@id".into()));
    assert_eq!(app.input(), "[◫ Image #1: @id]");
    assert_eq!(app.active_trigger(), None);
}

#[test]
fn steering_queue_recall_and_restore_preserve_interleaved_inline_attachments() {
    let mut app = test_app();
    app.submit_user_message("working".into(), Vec::new());
    let (tx, _rx) = steering_channel();
    app.set_active_steering(Some(tx.clone()));

    type_text(&mut app, "compare ");
    app.attach_bytes(b"img-a", "image/png", Some("a.png".into()));
    type_text(&mut app, " with ");
    app.attach_bytes(b"img-b", "image/png", Some("b.png".into()));

    let Some(AppAction::Steer { message, mode }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Steer action");
    };
    assert_eq!(mode, SteeringMode::Queue);
    assert_eq!(message.content.len(), 4);
    tx.send(message.clone(), mode).expect("queue steering");

    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(
        app.input(),
        "compare [◫ Image #1: a.png] with [◫ Image #2: b.png]"
    );
    let Some(AppAction::Steer {
        message: resubmitted,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Steer action after recall");
    };
    assert_eq!(resubmitted.content, message.content);

    tx.send(resubmitted, SteeringMode::Queue)
        .expect("requeue steering");
    type_text(&mut app, "local draft");
    app.apply_agent_event(AgentEvent::Error("boom".into()));

    assert_eq!(
        app.input(),
        "compare [◫ Image #1: a.png] with [◫ Image #2: b.png]\nlocal draft"
    );
    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action after restore");
    };
    assert_eq!(content.len(), 5);
    assert_eq!(
        content[0],
        ContentBlock::Text {
            text: "compare ".into(),
        }
    );
    assert!(matches!(
        content[1],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("a.png")
    ));
    assert_eq!(
        content[2],
        ContentBlock::Text {
            text: " with ".into(),
        }
    );
    assert!(matches!(
        content[3],
        ContentBlock::Attachment {
            ref filename,
            ..
        } if filename.as_deref() == Some("b.png")
    ));
    assert_eq!(
        content[4],
        ContentBlock::Text {
            text: "\nlocal draft".into(),
        }
    );
}

#[test]
fn shell_mode_pastes_large_text_inline_instead_of_attachment() {
    let mut app = test_app();
    let long_script = (1..=12)
        .map(|i| format!("echo line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");

    type_text(&mut app, "!");
    app.handle_paste(long_script.clone());

    assert_eq!(app.input(), format!("!{long_script}"));
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: long_script.clone(),
            inject: true,
        })
    );

    // Pasting a `!` or `/` prefixed multiline snippet into an empty composer also stays inline.
    let prefixed_shell = format!("!{long_script}");
    app.handle_paste(prefixed_shell.clone());
    assert_eq!(app.input(), prefixed_shell);
    app.set_input(String::new());

    let prefixed_cmd = format!("/compact {long_script}");
    app.handle_paste(prefixed_cmd.clone());
    assert_eq!(app.input(), prefixed_cmd);
    app.set_input(String::new());

    // Pasting into an active `/` command buffer also stays inline.
    type_text(&mut app, "/compact ");
    app.handle_paste(long_script.clone());
    assert_eq!(app.input(), format!("/compact {long_script}"));
}

#[test]
fn oversized_multiline_paste_reports_error_and_leaves_composer_unchanged() {
    let mut app = test_app().with_attachment_max_bytes(16);
    type_text(&mut app, "keep ");
    let oversized = (1..=10)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");

    app.handle_paste(oversized);

    assert_eq!(app.input(), "keep ");
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::System(msg) if msg.contains("failed to attach pasted text")
    )));
}

#[test]
fn leading_attachment_followed_by_space_is_not_dropped_by_ignore_space() {
    let mut app = test_app();
    let long_paste = (1..=10)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    app.handle_paste(long_paste);
    type_text(&mut app, " explain this");
    let action = app.handle_key(key(KeyCode::Enter));
    assert!(matches!(action, Some(AppAction::Submit { .. })));
    assert_eq!(app.history(), &["explain this"]);
}

#[test]
fn persistent_history_loads_regardless_of_builder_order_and_respects_config_gates() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let history_path = dir.path().join("history.jsonl");
    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    std::fs::create_dir_all(&proj_a).expect("create proj-a");
    std::fs::create_dir_all(&proj_b).expect("create proj-b");

    let mut cfg = TuiConfig::default();
    cfg.input.history.max_entry_bytes = 20;

    let mut app_a = test_app()
        .with_history_store(crate::HistoryStore::open(&history_path))
        .with_cwd(proj_a.display().to_string())
        .with_tui_config(cfg.clone());

    for prompt in [
        "first prompt",
        " secret prompt",
        "this prompt exceeds twenty bytes limit",
        "second prompt",
    ] {
        type_text(&mut app_a, prompt);
        _ = app_a.handle_key(key(KeyCode::Enter));
    }
    assert_eq!(app_a.history(), &["first prompt", "second prompt"]);

    // Builder order: tui_config -> cwd -> history_store.
    let reloaded_a = test_app()
        .with_tui_config(cfg.clone())
        .with_cwd(proj_a.display().to_string())
        .with_history_store(crate::HistoryStore::open(&history_path));
    assert_eq!(reloaded_a.history(), &["first prompt", "second prompt"]);

    // Builder order: history_store -> cwd -> disabled tui_config.
    let mut disabled_cfg = cfg;
    disabled_cfg.input.history.enabled = false;
    let disabled_app = test_app()
        .with_history_store(crate::HistoryStore::open(&history_path))
        .with_cwd(proj_a.display().to_string())
        .with_tui_config(disabled_cfg);
    assert_eq!(disabled_app.history(), [] as [&str; 0]);

    // Different project starts with empty project history.
    let app_b = test_app()
        .with_cwd(proj_b.display().to_string())
        .with_history_store(crate::HistoryStore::open(&history_path));
    assert_eq!(app_b.history(), [] as [&str; 0]);
}

#[test]
fn reverse_search_flattens_multiline_previews_restores_raw_and_toggles_scope_with_tab() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let history_path = dir.path().join("history.jsonl");
    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    std::fs::create_dir_all(&proj_a).expect("create proj-a");
    std::fs::create_dir_all(&proj_b).expect("create proj-b");

    let mut store = crate::HistoryStore::open(&history_path);
    let cfg = TuiConfig::default().input.history;
    let norm_a =
        ox_core::session::SessionStore::normalize_working_dir(&proj_a.display().to_string());
    let norm_b =
        ox_core::session::SessionStore::normalize_working_dir(&proj_b.display().to_string());
    store.append(&norm_b, "from project b", &cfg);
    store.append(&norm_a, "line one\nline two", &cfg);

    let mut app = test_app()
        .with_cwd(proj_a.display().to_string())
        .with_history_store(crate::HistoryStore::open(&history_path));

    app.handle_key(ctrl('r'));
    match app.overlay() {
        Some(Overlay::Select { title, list, .. }) => {
            assert_eq!(title, "Reverse search (this project)");
            assert_eq!(list.items, vec!["line one ↵ line two"]);
        }
        other => panic!("expected ReverseSearch Select overlay, got {other:?}"),
    }

    app.handle_key(key(KeyCode::Tab));
    match app.overlay() {
        Some(Overlay::Select { title, list, .. }) => {
            assert_eq!(title, "Reverse search (all projects)");
            assert_eq!(list.items, vec!["line one ↵ line two", "from project b"]);
        }
        other => panic!("expected all-projects Select overlay, got {other:?}"),
    }

    app.handle_key(key(KeyCode::Tab));
    match app.overlay() {
        Some(Overlay::Select { title, list, .. }) => {
            assert_eq!(title, "Reverse search (this project)");
            assert_eq!(list.items, vec!["line one ↵ line two"]);
        }
        other => panic!("expected project Select overlay, got {other:?}"),
    }

    app.handle_key(key(KeyCode::Enter));
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "line one\nline two");

    // Filter and select a non-zero item in all-projects mode.
    app.handle_key(ctrl('r'));
    app.handle_key(key(KeyCode::Tab));
    type_text(&mut app, "project b");
    assert_eq!(
        app.overlay().map(Overlay::filtered_items),
        Some(vec!["from project b"])
    );
    app.handle_key(key(KeyCode::Enter));
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "from project b");

    // Empty-history project falls back to all-projects reverse search on Ctrl+R.
    let proj_c = dir.path().join("proj-c");
    std::fs::create_dir_all(&proj_c).expect("create proj-c");
    let mut app_c = test_app()
        .with_cwd(proj_c.display().to_string())
        .with_history_store(crate::HistoryStore::open(&history_path));
    app_c.handle_key(ctrl('r'));
    match app_c.overlay() {
        Some(Overlay::Select { title, list, .. }) => {
            assert_eq!(title, "Reverse search (all projects)");
            assert_eq!(list.items, vec!["line one ↵ line two", "from project b"]);
        }
        other => panic!("expected all-projects fallback Select overlay, got {other:?}"),
    }
}

#[test]
fn history_slash_command_opens_search_and_clears_project_or_all() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let history_path = dir.path().join("history.jsonl");
    let proj_a = dir.path().join("proj-a");
    let proj_b = dir.path().join("proj-b");
    std::fs::create_dir_all(&proj_a).expect("create proj-a");
    std::fs::create_dir_all(&proj_b).expect("create proj-b");

    let mut store = crate::HistoryStore::open(&history_path);
    let cfg = TuiConfig::default().input.history;
    let norm_a =
        ox_core::session::SessionStore::normalize_working_dir(&proj_a.display().to_string());
    let norm_b =
        ox_core::session::SessionStore::normalize_working_dir(&proj_b.display().to_string());
    store.append(&norm_a, "prompt a", &cfg);
    store.append(&norm_b, "prompt b", &cfg);

    let mut app = test_app()
        .with_cwd(proj_a.display().to_string())
        .with_history_store(crate::HistoryStore::open(&history_path));

    type_text(&mut app, "/history");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_some());
    assert_eq!(
        app.overlay().map(Overlay::filtered_items),
        Some(vec!["prompt a"])
    );
    app.handle_key(key(KeyCode::Esc));

    type_text(&mut app, "/history clear");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.history(), [] as [&str; 0]);
    let reopened = crate::HistoryStore::open(&history_path);
    assert_eq!(reopened.load_project(&norm_a, 10), Vec::<String>::new());
    assert_eq!(reopened.load_project(&norm_b, 10), vec!["prompt b"]);

    type_text(&mut app, "/history clear --all");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        crate::HistoryStore::open(&history_path).load_all(10),
        Vec::<String>::new()
    );
}

#[test]
fn detach_task_double_press_ctrl_b_shows_urgent_notice_and_emits_action() {
    let mut app = test_app();
    let now = Instant::now();

    assert_eq!(app.handle_key_at(ctrl('b'), now), None);
    assert!(app.notices().primary().is_none());
    assert_eq!(
        app.handle_key_at(ctrl('b'), now + Duration::from_millis(100)),
        None
    );

    let detach = DetachHandle::new();
    app.set_active_detach(Some(detach.clone()));
    assert!(!app.can_detach_running_task());

    let _guard = detach.arm_for_test(CancellationToken::new());
    assert!(app.can_detach_running_task());

    assert_eq!(app.handle_key_at(ctrl('b'), now), None);
    assert!(app.is_detach_confirm_pending());
    let notice = app.notices().primary().expect("urgent detach notice");
    assert!(notice.urgent);
    assert_eq!(
        notice.message,
        "Press Ctrl+B again to move running task to background"
    );
    assert_eq!(notice.action_hint.as_deref(), Some("Esc to cancel"));
    assert_eq!(
        app.next_transient_expiry(now),
        Some(now + DETACH_CONFIRM_WINDOW)
    );

    let expired_at = now + DETACH_CONFIRM_WINDOW + Duration::from_millis(1);
    assert!(app.expire_transients(expired_at));
    assert!(!app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_none());
    assert_eq!(app.next_transient_expiry(expired_at), None);

    let second_start = expired_at + Duration::from_millis(10);
    assert_eq!(app.handle_key_at(ctrl('b'), second_start), None);
    assert!(app.notices().primary().is_some());
    assert_eq!(
        app.handle_key_at(ctrl('b'), second_start + Duration::from_millis(100)),
        Some(AppAction::DetachRunningTask)
    );
    assert!(!app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_none());

    _ = app.open_diff_pane(true);
    let diff_start = second_start + Duration::from_millis(200);
    assert_eq!(app.handle_key_at(ctrl('b'), diff_start), None);
    assert_eq!(
        app.handle_key_at(ctrl('b'), diff_start + Duration::from_millis(100)),
        Some(AppAction::DetachRunningTask)
    );

    let custom_toml = toml::toml! {
        "detach-task" = "ctrl+x ctrl+b"
    };
    let cfg = crate::input::keymap::parse_keybindings_table(custom_toml)
        .expect("custom detach keybinding should parse");
    let keymap = crate::input::keymap::Keymap::from_config(&cfg).expect("custom keymap");
    let mut custom_app = test_app().with_keymap(keymap);
    custom_app.set_active_detach(Some(detach));
    assert_eq!(custom_app.handle_key_at(ctrl('x'), now), None);
    let custom_notice = custom_app
        .notices()
        .primary()
        .expect("custom urgent detach notice");
    assert!(custom_notice.urgent);
    assert_eq!(
        custom_notice.message,
        "Press Ctrl+B to move running task to background"
    );
    assert_eq!(custom_notice.action_hint.as_deref(), Some("Esc to cancel"));
    assert_eq!(
        custom_app.handle_key_at(ctrl('b'), now + Duration::from_millis(100)),
        Some(AppAction::DetachRunningTask)
    );
}

#[test]
fn esc_cancels_pending_detach_chord_without_fallthrough_and_other_keys_redispatch() {
    let mut app = test_app();
    let now = Instant::now();
    let detach = DetachHandle::new();
    let _guard = detach.arm_for_test(CancellationToken::new());
    app.set_active_detach(Some(detach));
    app.hint_engine_mut()
        .push_dynamic("test.detach_esc", "Keep this hint active", 100);
    app.evaluate_hints();
    assert!(app.active_hint().is_some());

    assert_eq!(app.handle_key_at(ctrl('b'), now), None);
    assert!(app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_some());

    let esc_time = now + Duration::from_millis(50);
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), esc_time), None);
    assert!(!app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_none());
    assert!(
        app.active_hint().is_some(),
        "Esc cancelling pending detach chord must not dismiss active hint"
    );
    assert!(
        app.fullscreen().is_none(),
        "Esc cancelling pending detach chord must not open rewind"
    );

    let rearm_time = esc_time + Duration::from_millis(50);
    assert_eq!(app.handle_key_at(ctrl('b'), rearm_time), None);
    assert!(app.is_detach_confirm_pending());
    assert_eq!(
        app.handle_key_at(key('z'), rearm_time + Duration::from_millis(50)),
        None
    );
    assert!(!app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_none());
    assert_eq!(app.input(), "z");

    _ = app.open_diff_pane(true);
    assert!(app.is_diff_pane_focused());
    let diff_arm_time = rearm_time + Duration::from_millis(100);
    assert_eq!(app.handle_key_at(ctrl('b'), diff_arm_time), None);
    assert!(app.is_detach_confirm_pending());
    assert_eq!(
        app.handle_key_at(key(KeyCode::Esc), diff_arm_time + Duration::from_millis(50)),
        None
    );
    assert!(!app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_none());
    assert!(
        app.is_diff_pane_focused(),
        "Esc cancelling pending detach chord must keep DiffPane focused"
    );

    let clear_time = diff_arm_time + Duration::from_millis(100);
    assert_eq!(app.handle_key_at(ctrl('b'), clear_time), None);
    assert!(app.is_detach_confirm_pending());
    app.set_active_detach(None);
    assert!(!app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_none());
}

#[test]
fn detach_chord_ending_in_esc_omits_cancel_hint_and_executes_detach() {
    let now = Instant::now();
    let detach = DetachHandle::new();
    let _guard = detach.arm_for_test(CancellationToken::new());
    let custom_toml = toml::toml! {
        "detach-task" = "ctrl+b esc"
    };
    let cfg = crate::input::keymap::parse_keybindings_table(custom_toml)
        .expect("custom detach keybinding should parse");
    let keymap = crate::input::keymap::Keymap::from_config(&cfg).expect("custom keymap");
    let mut app = test_app().with_keymap(keymap);
    app.set_active_detach(Some(detach));

    assert_eq!(app.handle_key_at(ctrl('b'), now), None);
    assert!(app.is_detach_confirm_pending());
    let notice = app.notices().primary().expect("urgent detach notice");
    assert_eq!(
        notice.message,
        "Press Esc to move running task to background"
    );
    assert_eq!(notice.action_hint, None);

    assert_eq!(
        app.handle_key_at(key(KeyCode::Esc), now + Duration::from_millis(50)),
        Some(AppAction::DetachRunningTask)
    );
    assert!(!app.is_detach_confirm_pending());
    assert!(app.notices().primary().is_none());
}

#[test]
fn exit_guard_warns_on_ctrl_c_and_confirms_on_quit_when_background_tasks_running() {
    let mut app = test_app();
    let now = Instant::now();

    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "explorer-1".to_owned(),
        description: "scan repository".to_owned(),
        profile: Some("explorer".to_owned()),
        model: TEST_MODEL.to_owned(),
        reasoning_effort: None,
        context_window: None,
        usage: ox_core::client::Usage::default(),
        lifecycle: SpawnLifecycle::OneShot,
        state: TeammateState::Running,
        turns: 1,
        session_id: Some("child-session-1".to_owned()),
    }));
    assert_eq!(app.active_task_count(), 1);

    assert_eq!(app.handle_key_at(ctrl('c'), now), None);
    let notice = app.notices().primary().expect("urgent quit notice");
    assert!(notice.urgent);
    assert_eq!(
        notice.message,
        "Unfinished work (1 background task). Press Ctrl+C again to cancel and exit"
    );

    let after_quit_cmd = {
        type_text(&mut app, "/quit");
        app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(50))
    };
    assert_eq!(after_quit_cmd, None);
    assert!(!app.should_quit());
    assert!(app.overlay().is_some());

    assert_eq!(
        app.handle_key_at(key(KeyCode::Down), now + Duration::from_millis(100)),
        None
    );
    assert_eq!(
        app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(150)),
        None
    );
    assert!(!app.should_quit());
    assert!(app.overlay().is_none());

    type_text(&mut app, "/quit");
    assert_eq!(
        app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(200)),
        None
    );
    assert_eq!(
        app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(250)),
        Some(AppAction::Quit)
    );
    assert!(app.should_quit());
}

#[test]
fn clear_input_clears_multiline_buffer_supports_undo_and_is_noop_when_empty() {
    let mut app = test_app();

    assert_eq!(app.handle_key(alt('u')), None);
    assert_eq!(app.input(), "");
    assert_eq!(app.quit_confirm_hint(), None);
    assert!(!app.should_quit());

    type_text(&mut app, "line one");
    app.handle_key(shift(KeyCode::Enter));
    type_text(&mut app, "line two");
    assert_eq!(app.input(), "line one\nline two");

    assert_eq!(app.handle_key(alt('u')), None);
    assert_eq!(app.input(), "");
    assert_eq!(app.cursor(), 0);
    assert_eq!(app.quit_confirm_hint(), None);

    assert_eq!(app.handle_key(ctrl('_')), None);
    assert_eq!(app.input(), "line one\nline two");
}

#[test]
fn clear_input_clears_attachments_and_folded_paste_with_undo() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
    let long_paste = (1..=10)
        .map(|i| format!("payload line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut app = test_app().with_attachment_max_bytes(1024);
    type_text(&mut app, "see ");
    app.handle_paste(png.display().to_string());
    type_text(&mut app, " ");
    app.handle_paste(long_paste.clone());
    assert_eq!(
        app.input(),
        "see [◫ Image #1: shot.png] [◫ File #2: pasted-1.txt]"
    );

    assert_eq!(app.handle_key(alt('u')), None);
    assert_eq!(app.input(), "");

    assert_eq!(app.handle_key(ctrl('_')), None);
    assert_eq!(
        app.input(),
        "see [◫ Image #1: shot.png] [◫ File #2: pasted-1.txt]"
    );

    let Some(AppAction::Submit {
        content,
        loaded_skills,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Submit action after undo");
    };
    assert_eq!(loaded_skills, Vec::<String>::new());
    assert_eq!(content.len(), 3);
    assert_eq!(
        content[0],
        ContentBlock::Text {
            text: "see ".into(),
        }
    );
    assert!(matches!(
        content[1],
        ContentBlock::Attachment {
            ref media_type,
            ref filename,
            ..
        } if media_type == "image/png" && filename.as_deref() == Some("shot.png")
    ));
    assert_eq!(
        content[2],
        ox_core::attachments::attachment_from_bytes(
            long_paste.as_bytes(),
            "text/plain",
            Some("pasted-1.txt".into()),
            app.attachment_max_bytes(),
        )
        .expect("expected text attachment")
    );
}

#[test]
fn clear_input_during_history_browsing_preserves_history_entries() {
    let mut app = test_app();
    for prompt in ["first prompt", "second prompt"] {
        type_text(&mut app, prompt);
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit { .. })
        ));
    }
    assert_eq!(app.history(), &["first prompt", "second prompt"]);

    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "second prompt");

    assert_eq!(app.handle_key(alt('u')), None);
    assert_eq!(app.input(), "");
    assert_eq!(app.history(), &["first prompt", "second prompt"]);

    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "second prompt");
    app.handle_key(ctrl('p'));
    assert_eq!(app.input(), "first prompt");
}

#[test]
fn clear_input_while_busy_clears_buffer_without_interrupting_turn() {
    let mut app = test_app();
    app.submit_user_message("working".into(), Vec::new());
    assert!(app.is_busy());
    type_text(&mut app, "draft line 1");
    app.handle_key(shift(KeyCode::Enter));
    type_text(&mut app, "draft line 2");

    assert_eq!(app.handle_key(alt('u')), None);
    assert_eq!(app.input(), "");
    assert!(app.is_busy());
    assert_eq!(app.quit_confirm_hint(), None);
}

#[test]
fn unfinished_work_summary_covers_all_active_work_categories_and_list_joins() {
    let mut app = test_app();
    assert_eq!(app.unfinished_work_summary(), None);

    app.submit_user_message("working".into(), Vec::new());
    assert_eq!(
        app.unfinished_work_summary().as_deref(),
        Some("an active turn")
    );

    type_text(&mut app, "/compact");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.unfinished_work_summary().as_deref(),
        Some("an active turn and a queued compaction")
    );

    let (steering_tx, _steering_rx) = steering_channel();
    app.set_active_steering(Some(steering_tx.clone()));
    steering_tx
        .send(SteeringMessage::text("follow up"), SteeringMode::Queue)
        .expect("queue steering message");
    assert_eq!(
        app.unfinished_work_summary().as_deref(),
        Some("an active turn, a queued compaction, and 1 queued message")
    );

    app.queue_pending_submit(
        vec![ContentBlock::Text {
            text: "queued".to_owned(),
        }],
        Vec::new(),
        None,
    );
    app.apply_team_event(spawn_subagent_event(
        "worker-1",
        "scan",
        TeammateState::Running,
    ));
    app.apply_team_event(spawn_subagent_event(
        "worker-2",
        "lint",
        TeammateState::Running,
    ));
    let rx1 = enqueue_bash_permission(&mut app, "ls");
    let rx2 = enqueue_bash_permission(&mut app, "pwd");
    assert_eq!(
        app.unfinished_work_summary().as_deref(),
        Some(
            "an active turn, a queued compaction, 2 queued messages, 2 background tasks, and 2 pending permission prompts"
        )
    );
    drop(rx2);
    assert_eq!(
        app.unfinished_work_summary().as_deref(),
        Some(
            "an active turn, a queued compaction, 2 queued messages, 2 background tasks, and 1 pending permission prompt"
        )
    );
    drop(rx1);
    assert_eq!(
        app.unfinished_work_summary().as_deref(),
        Some("an active turn, a queued compaction, 2 queued messages, and 2 background tasks")
    );

    let mut compact_app = test_app();
    compact_app.begin_manual_compaction();
    assert_eq!(
        compact_app.unfinished_work_summary().as_deref(),
        Some("compaction in progress")
    );
}

#[test]
fn exit_guard_protects_unfinished_work_across_quit_ctrl_d_fullscreen_and_active_permissions() {
    let now = Instant::now();

    let mut busy_app = test_app();
    busy_app.submit_user_message("working".into(), Vec::new());
    type_text(&mut busy_app, "/quit");
    assert_eq!(busy_app.handle_key_at(key(KeyCode::Enter), now), None);
    assert!(!busy_app.should_quit());
    match busy_app.overlay() {
        Some(Overlay::Confirm {
            title,
            message,
            confirm_label,
            cancel_label,
            ..
        }) => {
            assert_eq!(title, "Quit?");
            assert_eq!(
                message,
                "Unfinished work (an active turn). Cancel and exit?"
            );
            assert_eq!(confirm_label, "[y] Cancel & exit");
            assert_eq!(cancel_label, "[n] Stay");
        }
        other => panic!("expected quit confirmation overlay, got {other:?}"),
    }

    assert_eq!(
        busy_app.handle_key_at(key(KeyCode::Right), now + Duration::from_millis(50)),
        None
    );
    assert_eq!(
        busy_app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(100)),
        None
    );
    assert!(!busy_app.should_quit());
    assert!(busy_app.overlay().is_none());

    type_text(&mut busy_app, "/quit");
    assert_eq!(
        busy_app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(150)),
        None
    );
    assert_eq!(
        busy_app.handle_key_at(key(KeyCode::Enter), now + Duration::from_millis(200)),
        Some(AppAction::Quit)
    );
    assert!(busy_app.should_quit());

    let mut eof_app = test_app();
    eof_app.queue_pending_submit(
        vec![ContentBlock::Text {
            text: "queued".to_owned(),
        }],
        Vec::new(),
        None,
    );
    assert_eq!(eof_app.handle_key_at(ctrl('d'), now), None);
    let eof_notice = eof_app.notices().primary().expect("urgent ctrl+d notice");
    assert!(eof_notice.urgent);
    assert_eq!(
        eof_notice.message,
        "Unfinished work (1 queued message). Press Ctrl+D again to cancel and exit"
    );
    assert_eq!(
        eof_app.handle_key_at(ctrl('d'), now + Duration::from_millis(100)),
        Some(AppAction::Quit)
    );

    let mut fullscreen_app = test_app().with_messages(vec![Message::user("hello")]);
    fullscreen_app
        .keymap_mut()
        .bind(KeyChord::ctrl('q'), CommandId::Quit);
    type_text(&mut fullscreen_app, "/rewind");
    assert_eq!(fullscreen_app.handle_key_at(key(KeyCode::Enter), now), None);
    assert!(fullscreen_app.fullscreen().is_some());
    fullscreen_app.apply_team_event(spawn_subagent_event(
        "worker-1",
        "check",
        TeammateState::Running,
    ));
    assert_eq!(
        fullscreen_app.handle_key_at(ctrl('q'), now + Duration::from_millis(50)),
        None
    );
    assert!(
        fullscreen_app.fullscreen().is_none(),
        "quit confirmation must close fullscreen so the confirmation overlay is visible"
    );
    assert!(fullscreen_app.overlay().is_some());
    assert!(!fullscreen_app.should_quit());

    let mut perm_app = test_app();
    perm_app
        .keymap_mut()
        .bind(KeyChord::ctrl('q'), CommandId::Quit);
    let _rx = enqueue_bash_permission(&mut perm_app, "rm -rf /tmp/demo");
    assert!(perm_app.has_active_permission_overlay());
    assert_eq!(perm_app.handle_key_at(ctrl('q'), now), None);
    assert!(!perm_app.should_quit());
    assert!(
        perm_app.has_active_permission_overlay(),
        "quit confirmation must not bypass active permission overlay guard"
    );
}

#[test]
fn ctrl_u_clears_slash_command_after_esc_dismisses_popup_and_after_armed_esc_chord() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.commands_mut()
        .register("plan", "Switch to plan mode", |_| {
            crate::input::command::CommandEffect::system_message("plan")
        });
    for (idx, ch) in "/plan".chars().enumerate() {
        let now = t0 + Duration::from_millis(u64::try_from(idx).expect("small idx") * 10);
        assert_eq!(app.handle_key_at(key(ch), now), None);
    }
    assert!(
        app.active_trigger().is_some(),
        "typing /plan should activate the slash completion popup"
    );

    // First Esc dismisses the slash popup while keeping the draft.
    let t1 = t0 + Duration::from_millis(100);
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t1), None);
    assert!(app.active_trigger().is_none());
    assert_eq!(app.input(), "/plan");

    // Ctrl+U immediately clears the line after popup dismissal.
    assert_eq!(
        app.handle_key_at(ctrl('u'), t1 + Duration::from_millis(20)),
        None
    );
    assert_eq!(app.input(), "");

    // Second scenario: Esc dismisses popup, another Esc arms the Esc-Esc chord, and Ctrl+U still
    // replays and clears the draft without getting swallowed by the pending Esc prefix.
    for (idx, ch) in "/plan".chars().enumerate() {
        let now = t1 + Duration::from_millis(100 + u64::try_from(idx).expect("small idx") * 10);
        assert_eq!(app.handle_key_at(key(ch), now), None);
    }
    assert!(app.active_trigger().is_some());
    let t2 = t1 + Duration::from_millis(200);
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t2), None);
    assert!(app.active_trigger().is_none());
    assert_eq!(
        app.handle_key_at(key(KeyCode::Esc), t2 + Duration::from_millis(20)),
        None
    );
    assert_eq!(
        app.handle_key_at(ctrl('u'), t2 + Duration::from_millis(40)),
        None
    );
    assert_eq!(app.input(), "");
}

#[test]
fn alt_ctrl_u_decomposes_into_esc_then_ctrl_u_for_slash_popup_and_armed_esc_chord() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.commands_mut()
        .register("plan", "Switch to plan mode", |_| {
            crate::input::command::CommandEffect::system_message("plan")
        });

    for (idx, ch) in "/plan".chars().enumerate() {
        let now = t0 + Duration::from_millis(u64::try_from(idx).expect("small idx") * 10);
        assert_eq!(app.handle_key_at(key(ch), now), None);
    }
    assert!(
        app.active_trigger().is_some(),
        "typing /plan should activate the slash completion popup"
    );

    let t1 = t0 + Duration::from_millis(100);
    assert_eq!(app.handle_key_at(alt(ctrl('u')), t1), None);
    assert!(app.active_trigger().is_none());
    assert_eq!(app.input(), "");

    for (idx, ch) in "/plan".chars().enumerate() {
        let now = t1 + Duration::from_millis(100 + u64::try_from(idx).expect("small idx") * 10);
        assert_eq!(app.handle_key_at(key(ch), now), None);
    }
    assert!(app.active_trigger().is_some());

    let t2 = t1 + Duration::from_millis(200);
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t2), None);
    assert!(app.active_trigger().is_none());
    assert_eq!(app.input(), "/plan");

    assert_eq!(
        app.handle_key_at(alt(ctrl('u')), t2 + Duration::from_millis(20)),
        None
    );
    assert_eq!(app.input(), "");

    type_text(&mut app, "keep");
    let repeat = KeyEvent {
        code: KeyCode::Char('u'),
        modifiers: KeyModifiers::CONTROL | KeyModifiers::ALT,
        kind: KeyEventKind::Repeat,
        state: KeyEventState::NONE,
    };
    assert_eq!(
        app.handle_key_at(repeat, t2 + Duration::from_millis(100)),
        None
    );
    assert_eq!(app.input(), "keep");
}

#[test]
fn explicit_ctrl_alt_keybinding_is_not_decomposed() {
    let t0 = Instant::now();
    let mut single_app = test_app();
    single_app
        .keymap_mut()
        .bind(KeyChord::ctrl('u').with_alt(), CommandId::ToggleExpand);
    type_text(&mut single_app, "keep");
    assert!(!single_app.expanded());

    assert_eq!(single_app.handle_key_at(alt(ctrl('u')), t0), None);
    assert!(single_app.expanded());
    assert_eq!(single_app.input(), "keep");

    let mut multi_app = test_app();
    multi_app.keymap_mut().bind(
        KeySequence::from_chords(vec![KeyChord::ctrl('u').with_alt(), KeyChord::ctrl('k')]),
        CommandId::ToggleExpand,
    );
    type_text(&mut multi_app, "keep");
    assert!(!multi_app.expanded());

    assert_eq!(multi_app.handle_key_at(alt(ctrl('u')), t0), None);
    assert!(multi_app.pending_chord.is_some());
    assert!(!multi_app.expanded());
    assert_eq!(multi_app.input(), "keep");

    assert_eq!(
        multi_app.handle_key_at(ctrl('k'), t0 + Duration::from_millis(20)),
        None
    );
    assert!(multi_app.pending_chord.is_none());
    assert!(multi_app.expanded());
    assert_eq!(multi_app.input(), "keep");

    let mut continuation_app = test_app();
    let timeout = Duration::from_millis(continuation_app.tui_config.input.chord_timeout_ms);
    continuation_app.keymap_mut().bind(
        KeySequence::from_chords(vec![KeyChord::ctrl('k'), KeyChord::ctrl('u').with_alt()]),
        CommandId::ToggleExpand,
    );
    type_text(&mut continuation_app, "keep");
    assert!(!continuation_app.expanded());

    assert_eq!(continuation_app.handle_key_at(ctrl('k'), t0), None);
    assert!(continuation_app.pending_chord.is_some());
    assert_eq!(
        continuation_app.handle_key_at(alt(ctrl('u')), t0 + Duration::from_millis(20)),
        None
    );
    assert!(continuation_app.pending_chord.is_none());
    assert!(continuation_app.expanded());
    assert_eq!(continuation_app.input(), "keep");

    let t1 = t0 + Duration::from_millis(100);
    assert_eq!(continuation_app.handle_key_at(ctrl('k'), t1), None);
    assert!(continuation_app.pending_chord.is_some());
    assert_eq!(
        continuation_app.handle_key_at(alt(ctrl('u')), t1 + timeout + Duration::from_millis(1)),
        None
    );
    assert!(continuation_app.pending_chord.is_none());
    assert!(continuation_app.expanded());
    assert_eq!(continuation_app.input(), "");
}

fn test_app_no_hint_cooldown() -> App {
    let mut cfg = TuiConfig::default();
    cfg.hints.cooldown_secs = 0;
    cfg.hints.min_interval_secs = 0;
    test_app().with_tui_config(cfg)
}
