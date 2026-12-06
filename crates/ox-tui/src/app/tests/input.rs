use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseEvent, MouseEventKind,
};
use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMode};
use ox_core::client::StopReason;
use ox_core::message::Message;

use super::super::{App, AppAction, FullscreenMode, TranscriptEntry};
use super::{key, type_text};
use crate::input::keymap::{CommandId, KeyChord};
use crate::input::overlay::Overlay;
use crate::style::config::{TuiConfigPatch, TuiInputPatch, TuiMousePatch, resolve_tui_config};

#[test]
fn handle_key_edits_input_and_submits() {
    let mut app = App::new("gemini-4-hydrogen");

    // Ignore non-press events
    let release = KeyEvent {
        code: KeyCode::Char('x'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release,
        state: KeyEventState::NONE,
    };
    assert_eq!(app.handle_key(release), None);
    assert_eq!(app.input(), "");

    // Edit UTF-8 input
    app.handle_key(key(KeyCode::Char('h')));
    app.handle_key(key(KeyCode::Char('é')));
    app.handle_key(key(KeyCode::Left));
    app.handle_key(key(KeyCode::Char('i')));
    assert_eq!(app.input(), "hié");

    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.input(), "hé");

    app.handle_key(key(KeyCode::Home));
    app.handle_key(key(KeyCode::Delete));
    assert_eq!(app.input(), "é");

    app.handle_key(key(KeyCode::End));
    app.handle_key(key(KeyCode::Right));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    app.handle_key(key(KeyCode::Char('2')));
    assert_eq!(app.input(), "é\n2");

    // Submit clears input and returns Submit action
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: "é\n2".into(),
            attachments: Vec::new()
        })
    );
    assert_eq!(app.input(), "");
    assert_eq!(app.cursor(), 0);

    // Empty or whitespace-only input does not submit
    app.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    // Submitting while busy queues a steering message
    app.submit_user_message("hi".into(), Vec::new());
    app.handle_key(key(KeyCode::Char('a')));
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Steer {
            text: " a".into(),
            mode: ox_core::agent::SteeringMode::Queue,
        })
    );
}

#[test]
fn handle_key_scrolls_toggles_expand_and_quits_safely() {
    let mut app = App::new("gemini-4-hydrogen");

    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(app.scroll(), 1);
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll(), 6);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    assert_eq!(app.scroll(), 5);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.scroll(), 0);
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    assert_eq!(app.scroll(), 0);

    // Ctrl+O toggles expanded tool output
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(app.expanded());
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(!app.expanded());

    // Esc does not quit
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(!app.should_quit());

    // Ctrl+D quits only when input is empty
    app.handle_key(key(KeyCode::Char('a')));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        None
    );
    assert!(!app.should_quit());

    // Ctrl+C always quits
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(AppAction::Quit)
    );
    assert!(app.should_quit());

    // Ctrl+D on empty input quits
    let mut app2 = App::new("gemini-4-hydrogen");
    assert_eq!(
        app2.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Some(AppAction::Quit)
    );
    assert!(app2.should_quit());

    // User keymap override
    let mut app3 = App::new("gemini-4-hydrogen");
    app3.keymap_mut().bind(KeyChord::ctrl('q'), CommandId::Quit);
    assert_eq!(
        app3.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(AppAction::Quit)
    );
}

#[test]
fn ctrl_d_deletes_at_cursor_when_non_empty_and_quits_when_empty() {
    let mut app = App::new("gemini-4-hydrogen");
    type_text(&mut app, "ab");

    // Move cursor onto `'b'` and press Ctrl+D.
    app.handle_key(key(KeyCode::Left));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(app.input(), "a");
    assert!(!app.should_quit());

    // Move cursor onto `'a'` and press Ctrl+D to empty the buffer without quitting.
    app.handle_key(key(KeyCode::Left));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(app.input(), "");
    assert!(!app.should_quit());

    // Ctrl+D on an empty buffer quits.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Some(AppAction::Quit)
    );
    assert!(app.should_quit());
}

#[test]
fn unbound_alt_and_super_chords_do_not_insert_character() {
    let mut app = App::new("gemini-4-hydrogen");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT)),
        None
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::SUPER)),
        None
    );
    assert_eq!(app.input(), "");
}

#[test]
fn modern_editing_chords_edit_input_buffer() {
    let mut app = App::new("gemini-4-hydrogen");
    type_text(&mut app, "one two three");

    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
    app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "one");

    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "one two three");

    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "one two ");

    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
    app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::ALT));
    assert_eq!(app.input(), "one  ");

    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), " ");
}

#[test]
fn history_navigation_preserves_draft_deduplicates_and_resets_on_edit() {
    let mut app = App::new("gemini-4-hydrogen");

    // Empty history ignores Ctrl+P and Ctrl+N.
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "");

    // Submit prompts with a consecutive duplicate.
    for prompt in ["first", "second", "second"] {
        type_text(&mut app, prompt);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: prompt.into(),
                attachments: Vec::new()
            })
        );
    }
    assert_eq!(app.history(), &["first", "second"]);

    // Type a draft, navigate back and forth, and verify draft restoration.
    type_text(&mut app, "my draft");
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "second");
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "first");
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "first");

    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "second");
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "my draft");

    // Editing a recalled entry resets history browsing so Ctrl+N does not overwrite it.
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "second");
    app.handle_key(key(KeyCode::Char('!')));
    assert_eq!(app.input(), "second!");
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "second!");
}

#[test]
fn up_and_down_navigate_multiline_input_before_history_boundaries() {
    let mut app = App::new("gemini-4-hydrogen");

    for prompt in ["older prompt", "recent prompt"] {
        type_text(&mut app, prompt);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: prompt.into(),
                attachments: Vec::new(),
            })
        );
    }

    type_text(&mut app, "line one");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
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
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(app.scroll(), 1);
    assert_eq!(app.input(), "line one\nline two");
}

#[test]
fn undo_and_redo_chords_restore_and_reapply_input_edits() {
    let mut app = App::new("gemini-4-hydrogen");
    type_text(&mut app, "hello world");
    assert_eq!(app.input(), "hello world");

    app.handle_key(KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "hello ");

    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::SUPER));
    assert_eq!(app.input(), "hello");

    app.handle_key(KeyEvent::new(
        KeyCode::Char('Z'),
        KeyModifiers::SUPER | KeyModifiers::SHIFT,
    ));
    assert_eq!(app.input(), "hello ");

    app.handle_key(KeyEvent::new(
        KeyCode::Char('_'),
        KeyModifiers::ALT | KeyModifiers::SHIFT,
    ));
    assert_eq!(app.input(), "hello world");

    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "hello ");
    app.handle_key(KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL));
    assert_eq!(app.input(), "hello world");

    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::SUPER));
    assert_eq!(app.input(), "hello ");
    app.handle_key(key(KeyCode::Char('!')));
    assert_eq!(app.input(), "hello !");
    app.handle_key(KeyEvent::new(
        KeyCode::Char('z'),
        KeyModifiers::SUPER | KeyModifiers::SHIFT,
    ));
    assert_eq!(app.input(), "hello !");
}

#[test]
fn reverse_search_opens_newest_first_filters_cycles_and_applies_or_discards() {
    let mut app = App::new("gemini-4-hydrogen");

    // Empty history does not open reverse search.
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert!(app.overlay().is_none());

    for prompt in ["alpha one", "beta two", "alpha three"] {
        type_text(&mut app, prompt);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            Some(AppAction::Submit {
                text: prompt.into(),
                attachments: Vec::new()
            })
        );
    }

    // Open reverse search and verify newest-first order.
    type_text(&mut app, "untouched");
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_eq!(
        app.overlay().map(Overlay::filtered_items),
        Some(vec!["alpha three", "beta two", "alpha one"])
    );

    // Filter to "alpha", cycle with Ctrl+R, and accept with Enter.
    type_text(&mut app, "alpha");
    assert_eq!(
        app.overlay().map(Overlay::filtered_items),
        Some(vec!["alpha three", "alpha one"])
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "alpha one");

    // Opening reverse search and pressing Esc leaves input untouched.
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert!(app.overlay().is_some());
    app.handle_key(key(KeyCode::Esc));
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "alpha one");
}

#[test]
fn ctrl_g_opens_editor_only_when_idle() {
    let mut app = App::new("gemini-4-hydrogen");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        Some(AppAction::OpenEditor)
    );

    app.submit_user_message("busy".into(), Vec::new());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)),
        None
    );
}

#[test]
fn mouse_wheel_scrolls_transcript_and_ignores_events_while_overlay_is_open() {
    let mut app = App::new("gemini-4-hydrogen");
    assert!(app.mouse_capture());
    let disabled = App::new("gemini-4-hydrogen").with_mouse_capture(false);
    assert!(!disabled.mouse_capture());
    let reenabled = disabled.with_mouse_capture(true);
    assert!(reenabled.mouse_capture());

    let scroll_up = MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    let scroll_down = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };

    app.handle_mouse(scroll_up);
    assert_eq!(app.scroll(), 3);
    app.handle_mouse(scroll_up);
    assert_eq!(app.scroll(), 6);
    app.handle_mouse(scroll_down);
    assert_eq!(app.scroll(), 3);
    app.handle_mouse(scroll_down);
    app.handle_mouse(scroll_down);
    assert_eq!(app.scroll(), 0);

    // Open an overlay and verify mouse wheel events are ignored.
    app.open_overlay(Overlay::confirm("Confirm", "Proceed?"));
    app.handle_mouse(scroll_up);
    assert_eq!(app.scroll(), 0);
}

#[test]
fn tui_config_overrides_mouse_capture_and_scroll_lines() {
    let patch = TuiConfigPatch {
        input: Some(TuiInputPatch {
            mouse: Some(TuiMousePatch {
                capture: Some(false),
                scroll_lines: Some(5),
            }),
            ..TuiInputPatch::default()
        }),
        ..TuiConfigPatch::default()
    };
    let tui_config = resolve_tui_config(None, None, &patch);
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(tui_config);

    assert!(!app.mouse_capture());
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.scroll(), 5);

    // Zero scroll_lines is clamped to 1.
    let clamped_patch = TuiConfigPatch {
        input: Some(TuiInputPatch {
            mouse: Some(TuiMousePatch {
                scroll_lines: Some(0),
                ..TuiMousePatch::default()
            }),
            ..TuiInputPatch::default()
        }),
        ..TuiConfigPatch::default()
    };
    let clamped = resolve_tui_config(None, None, &clamped_patch);
    assert_eq!(clamped.input.mouse.scroll_lines, 1);
}

#[test]
fn submit_while_busy_emits_queue_steering_and_ctrl_enter_emits_interrupt() {
    let mut app = App::new("gemini-4-hydrogen");

    // Ctrl+Enter while idle does nothing.
    type_text(&mut app, "idle");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(app.input(), "idle");

    // Start a turn so the app becomes busy.
    app.set_input(String::new());
    app.submit_user_message("initial".into(), Vec::new());
    assert!(app.is_busy());

    // Enter while busy emits queued steering.
    type_text(&mut app, "follow up");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Steer {
            text: "follow up".into(),
            mode: SteeringMode::Queue,
        })
    );
    assert_eq!(app.input(), "");

    // Ctrl+Enter while busy emits interrupt steering.
    type_text(&mut app, "stop and switch");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        Some(AppAction::Steer {
            text: "stop and switch".into(),
            mode: SteeringMode::Interrupt,
        })
    );
    assert_eq!(app.input(), "");

    // SteeringInjected appends the user entry to the transcript.
    app.apply_agent_event(AgentEvent::SteeringInjected {
        content: "stop and switch".into(),
        mode: SteeringMode::Interrupt,
    });
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::User("stop and switch".into()))
    );
}

#[test]
fn bracketed_paste_inline_folded_atomic_backspace_expand_and_clear() {
    let mut app = App::new("gemini-4-hydrogen");

    // Short paste inserts inline with normalized line endings.
    app.handle_paste("hello\r\nworld\r!".into());
    assert_eq!(app.input(), "hello\nworld\n!");
    app.set_input(String::new());

    // Long paste folds into a chip and expands on submit.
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

    // Atomic Backspace removes the entire folded chip in one keystroke.
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.input(), "see: ");

    // Atomic Delete removes the entire folded chip when cursor is at its start.
    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "see: [Pasted text #2 +10 lines]");
    for _ in 0.."[Pasted text #2 +10 lines]".len() {
        assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    }
    assert_eq!(app.handle_key(key(KeyCode::Delete)), None);
    assert_eq!(app.input(), "see: ");

    // Paste is ignored while an inline overlay is open.
    app.open_palette();
    app.handle_paste("ignored while overlay open".into());
    assert_eq!(app.input(), "see: ");
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);

    // Re-paste and submit -> expands folded chip and clears paste store.
    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "see: [Pasted text #3 +10 lines]");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: format!("see: {expected_expanded}"),
            attachments: Vec::new(),
        })
    );
    assert_eq!(app.input(), "");

    // set_input resets paste store and chip counter.
    app.handle_paste(long_paste);
    assert_eq!(app.input(), "[Pasted text #1 +10 lines]");
    app.set_input(String::new());
    assert_eq!(app.expanded_input(), "");
}

#[test]
fn paste_media_file_stages_removes_and_submits_attachments() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let png = dir.path().join("diagram.png");
    let pdf = dir.path().join("spec.pdf");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
    std::fs::write(&pdf, b"%PDF-1.7\n").expect("write pdf");

    let mut app = App::new("gemini-4-hydrogen").with_attachment_max_bytes(1024);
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

    // Ctrl+D must not quit while pending attachments remain.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        None
    );
    assert!(!app.should_quit());

    // Backspace at cursor 0 pops the last pending attachment.
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(
        app.pending_attachments()[0].label,
        "[image/png: diagram.png]"
    );

    // Attachment-only submit is allowed and clears pending attachments.
    let action = app.handle_key(key(KeyCode::Enter));
    let Some(AppAction::Submit { text, attachments }) = action else {
        panic!("expected attachment-only Submit action");
    };
    assert_eq!(text, "");
    assert_eq!(attachments.len(), 1);
    assert_eq!(app.pending_attachments(), []);

    let messages = app.submit_user_message(text, attachments);
    assert_eq!(messages.len(), 1);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::User("[image/png: diagram.png]".into())]
    );

    // Submitting while busy with pending attachments warns and keeps them.
    app.handle_paste(pdf.display().to_string());
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.pending_attachments().len(), 1);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Cannot attach files while the agent is busy.".into()
        ))
    );

    // Resumed sessions format attachment labels in transcript entries.
    app.replace_messages(messages);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::User("[image/png: diagram.png]".into())]
    );

    // Oversized media paste surfaces a system error without staging a chip.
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
    let mut app = App::new("test-model");
    app.replace_messages(vec![
        Message::user("first turn"),
        Message::assistant("first reply"),
    ]);

    let t0 = std::time::Instant::now();
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t0), None);
    assert!(app.fullscreen().is_none());

    // Second Esc within timeout opens fullscreen rewind mode.
    assert_eq!(
        app.handle_key_at(
            key(KeyCode::Esc),
            t0 + std::time::Duration::from_millis(200)
        ),
        None
    );
    assert!(matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_))));

    // Single Esc dismisses fullscreen rewind immediately with zero delay.
    assert_eq!(
        app.handle_key_at(
            key(KeyCode::Esc),
            t0 + std::time::Duration::from_millis(210)
        ),
        None
    );
    assert!(app.fullscreen().is_none());

    // First Esc followed by another Esc past timeout does not open rewind.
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
    let mut app = App::new("test-model");
    let t0 = std::time::Instant::now();
    let ctrl_key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

    // Ctrl+X Ctrl+E opens the external editor.
    assert_eq!(app.handle_key_at(ctrl_key('x'), t0), None);
    assert_eq!(
        app.handle_key_at(ctrl_key('e'), t0 + std::time::Duration::from_millis(100)),
        Some(AppAction::OpenEditor)
    );

    // Failed prefix Esc + 'a' replays 'a' into the input buffer.
    assert_eq!(app.handle_key_at(key(KeyCode::Esc), t0), None);
    assert_eq!(
        app.handle_key_at(
            key(KeyCode::Char('a')),
            t0 + std::time::Duration::from_millis(50)
        ),
        None
    );
    assert_eq!(app.input(), "a");

    // Failed prefix Ctrl+X + Ctrl+A replays Ctrl+A (MoveLineStart).
    assert_eq!(app.handle_key_at(ctrl_key('x'), t0), None);
    assert_eq!(
        app.handle_key_at(ctrl_key('a'), t0 + std::time::Duration::from_millis(50)),
        None
    );
    assert_eq!(app.cursor(), 0);
}

#[test]
fn chord_sequence_trigger_esc_is_zero_latency_and_ctrl_c_fast_paths() {
    let mut app = App::new("test-model");
    let t0 = std::time::Instant::now();
    let ctrl_key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

    // Typing '/' opens the slash-command trigger popup.
    app.handle_key_at(key(KeyCode::Char('/')), t0);
    assert!(app.active_trigger().is_some());

    // Single Esc dismisses the trigger immediately with zero delay.
    app.handle_key_at(key(KeyCode::Esc), t0 + std::time::Duration::from_millis(10));
    assert!(app.active_trigger().is_none());

    // Pending prefix is cleared by paste and Ctrl+C fast-paths immediately.
    app.handle_key_at(ctrl_key('x'), t0);
    app.handle_paste("hi".into());
    assert_eq!(
        app.handle_key_at(ctrl_key('e'), t0 + std::time::Duration::from_millis(10)),
        None,
        "Ctrl+E after paste should not complete Ctrl+X Ctrl+E"
    );

    app.handle_key_at(ctrl_key('x'), t0);
    assert_eq!(
        app.handle_key_at(ctrl_key('c'), t0 + std::time::Duration::from_millis(10)),
        Some(AppAction::Quit)
    );
    assert!(app.should_quit());
}

#[test]
fn page_scroll_step_adapts_to_viewport_height() {
    let app = App::new("test-model");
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
}

#[test]
fn page_up_and_page_down_use_viewport_page_scroll_step() {
    let mut app = App::new("test-model");
    app.set_viewport_height(24);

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
    let mut app = App::new("gemini-4-hydrogen");
    app.hint_engine_mut()
        .push_dynamic("test.priority", "Esc precedence tip", 100);
    app.evaluate_hints();
    assert!(app.active_hint().is_some());

    // Open an overlay: Esc closes the overlay without dismissing the active hint.
    app.open_palette();
    assert!(app.overlay().is_some());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        None
    );
    assert!(app.overlay().is_none());
    assert!(app.active_hint().is_some());

    // Activate a completion trigger: Esc closes the trigger without dismissing the active hint.
    for ch in "/he".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert!(app.active_trigger().is_some());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        None
    );
    assert!(app.active_trigger().is_none());
    assert!(app.active_hint().is_some());

    // With neither overlay nor trigger active, Esc dismisses the active hint.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        None
    );
    assert!(app.active_hint().is_none());
}

#[test]
fn disabled_hints_suppress_active_hint_on_done_and_paste() {
    let mut cfg = crate::style::config::TuiConfig::default();
    cfg.hints.enabled = false;
    let mut app = App::new("test-model").with_tui_config(cfg);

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
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ox_core::message::{AttachmentSource, ContentBlock};

    let mut app = App::new("test-model");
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

    let mut small_app = App::new("test-model").with_attachment_max_bytes(8);
    let big_uri = format!("data:image/png;base64,{}", "!".repeat(64));
    small_app.handle_paste_with_remote(big_uri, false);
    assert_eq!(small_app.input(), "");
    assert_eq!(small_app.pending_attachments(), []);
    let Some(TranscriptEntry::System(msg)) = small_app.entries().last() else {
        panic!("expected system notice for oversized data URI");
    };
    assert!(msg.contains("exceeds max attachment size"));

    let mut utf8_app = App::new("test-model");
    utf8_app.handle_paste_with_remote("你好 🎉".into(), false);
    assert_eq!(utf8_app.input(), "你好 🎉");

    let mut default_names = App::new("test-model");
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

    let mut tiny = App::new("test-model").with_attachment_max_bytes(2);
    tiny.attach_bytes(b"1234", "image/png", None);
    assert_eq!(tiny.pending_attachments(), []);
    assert!(matches!(
        tiny.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("failed to attach image")
    ));
}

#[test]
fn handle_paste_warns_on_missing_local_media_path_in_remote_session() {
    let mut app = App::new("test-model");
    app.handle_paste_with_remote("/Users/alice/Desktop/screenshot.png".into(), true);

    assert_eq!(app.input(), "");
    assert_eq!(app.pending_attachments(), []);
    let Some(TranscriptEntry::System(msg)) = app.entries().last() else {
        panic!("expected system notice for missing remote media path");
    };
    assert!(!msg.contains("OX_CLIPBOARD_SOCK"));
    assert!(!msg.contains("ox clip-serve"));
    assert!(msg.contains("data:image/...;base64,..."));
    assert!(msg.contains("scp"));
}

#[test]
fn paste_clipboard_keybindings_return_paste_clipboard_action() {
    let mut app = App::new("test-model");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL)),
        Some(AppAction::PasteClipboard)
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT)),
        Some(AppAction::PasteClipboard)
    );
}
