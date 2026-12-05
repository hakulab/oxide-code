use std::sync::Arc;

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseEvent, MouseEventKind,
};
use indoc::indoc;
use tempfile::TempDir;

use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMode};
use ox_core::client::{StopReason, Usage};
use ox_core::compaction::CompactionTrigger;
use ox_core::message::Message;
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};

use super::{
    App, AppAction, AppStatus, FullscreenMode, SubagentState, SubagentStatus, ToolCallStatus,
    TranscriptEntry,
};
use crate::input::command::CommandEffect;
use crate::input::keymap::{CommandId, KeyChord};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::style::config::{
    TuiConfigPatch, TuiInputPatch, TuiMousePatch, TuiTriggerPatch, resolve_tui_config,
};
use crate::style::theme::Theme;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}

#[test]
fn with_theme_sets_active_theme() {
    let mocha = Theme::by_name("catppuccin-mocha").expect("builtin catppuccin-mocha theme");
    let app = App::new("gemini-4-hydrogen").with_theme(mocha.clone());
    assert_eq!(app.theme(), &mocha);
}

#[test]
fn new_initializes_idle_state() {
    let app = App::new("gemini-4-hydrogen");
    assert_eq!(app.model(), "gemini-4-hydrogen");
    assert_eq!(app.entries(), []);
    assert_eq!(app.messages(), []);
    assert_eq!(app.input(), "");
    assert_eq!(app.cursor(), 0);
    assert_eq!(app.scroll(), 0);
    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(app.usage(), Usage::default());
    assert!(!app.expanded());
    assert!(app.overlay().is_none());
    assert!(app.last_overlay_outcome().is_none());
    assert!(!app.should_quit());
    assert!(!app.is_busy());
}

#[test]
fn submit_user_message_records_entry_and_sets_thinking() {
    let mut app = App::new("gemini-4-hydrogen");
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let messages = app.submit_user_message("hello".into(), Vec::new());
    assert_eq!(messages.len(), 1);
    assert_eq!(app.entries(), &[TranscriptEntry::User("hello".into())]);
    assert_eq!(app.status(), &AppStatus::Thinking);
    assert_eq!(app.scroll(), 0);
    assert!(app.is_busy());
}

#[test]
fn apply_agent_event_handles_streaming_tools_usage_and_done() {
    let mut app = App::new("gemini-4-hydrogen");

    app.apply_agent_event(AgentEvent::ThinkingDelta(String::new()));
    app.apply_agent_event(AgentEvent::ThinkingDelta("plan ".into()));
    app.apply_agent_event(AgentEvent::ThinkingDelta("steps".into()));
    assert_eq!(app.status(), &AppStatus::Thinking);

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "a.txt"}),
    });
    assert_eq!(app.status(), &AppStatus::RunningTool("read".into()));

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "contents".into(),
        is_error: false,
    });
    assert_eq!(app.status(), &AppStatus::Thinking);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "orphan".into(),
        name: "bash".into(),
        content: "boom".into(),
        is_error: true,
    });

    app.apply_agent_event(AgentEvent::TextDelta(String::new()));
    app.apply_agent_event(AgentEvent::TextDelta("Hello ".into()));
    app.apply_agent_event(AgentEvent::TextDelta("world".into()));
    assert_eq!(app.status(), &AppStatus::Streaming);

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 100,
        output_tokens: 40,
        reasoning_tokens: 10,
        cache_read_tokens: 5,
        cache_write_tokens: 2,
    }));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 50,
        output_tokens: 20,
        ..Usage::default()
    }));

    let history = vec![Message::user("hi"), Message::assistant("Hello world")];
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: history.clone(),
    });

    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(app.messages(), history.as_slice());
    assert_eq!(
        app.usage(),
        Usage {
            input_tokens: 150,
            output_tokens: 60,
            reasoning_tokens: 10,
            cache_read_tokens: 5,
            cache_write_tokens: 2,
        }
    );
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::Thinking("plan steps".into()),
            TranscriptEntry::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a.txt"}"#.into(),
                status: ToolCallStatus::Ok("contents".into()),
            },
            TranscriptEntry::ToolCall {
                id: "orphan".into(),
                name: "bash".into(),
                arguments: String::new(),
                status: ToolCallStatus::Error("boom".into()),
            },
            TranscriptEntry::Assistant("Hello world".into()),
        ]
    );
}

#[test]
fn apply_agent_event_handles_max_turns_and_error() {
    let mut app = App::new("gemini-4-hydrogen");

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::MaxTurnsReached,
        turns: 3,
        messages: Vec::new(),
    });
    app.apply_agent_event(AgentEvent::Error("wire timeout".into()));

    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::System("max turns (3) reached".into()),
            TranscriptEntry::System("error: wire timeout".into()),
        ]
    );
}

#[test]
fn clear_screen_hides_earlier_turns_without_mutating_history() {
    let mut app = App::new("gemini-4-hydrogen").with_clear_keep_turns(2);
    assert_eq!(app.clear_keep_turns(), 2);

    let mut history = Vec::new();
    for i in 1..=4 {
        let prompt = format!("turn-{i}");
        let reply = format!("reply-{i}");
        app.submit_user_message(prompt.clone(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(reply.clone()));
        history.push(Message::user(prompt));
        history.push(Message::assistant(reply));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: history.clone(),
        });
    }

    // Scroll up, then trigger Ctrl+L.
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
        Some(AppAction::ClearScreen)
    );
    assert_eq!(app.scroll(), 0);
    assert_eq!(app.hidden_turns(), 2);
    assert_eq!(app.entries().len(), 8);
    assert_eq!(app.messages().len(), 8);
    assert_eq!(
        app.visible_entries(),
        &[
            TranscriptEntry::User("turn-3".into()),
            TranscriptEntry::Assistant("reply-3".into()),
            TranscriptEntry::User("turn-4".into()),
            TranscriptEntry::Assistant("reply-4".into()),
        ]
    );

    // /clear-screen 1 keeps only the latest turn.
    type_text(&mut app, "/clear-screen 1");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ClearScreen)
    );
    assert_eq!(app.hidden_turns(), 3);
    assert_eq!(
        app.visible_entries(),
        &[
            TranscriptEntry::User("turn-4".into()),
            TranscriptEntry::Assistant("reply-4".into()),
        ]
    );

    // /clear-screen 0 hides all turns while keeping history intact.
    type_text(&mut app, "/clear-screen 0");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ClearScreen)
    );
    assert_eq!(app.hidden_turns(), 4);
    assert_eq!(app.visible_entries(), []);
    assert_eq!(app.messages().len(), 8);

    // Keeping more turns than exist shows everything.
    app.clear_screen(Some(10));
    assert_eq!(app.hidden_turns(), 0);
    assert_eq!(app.visible_entries().len(), 8);
}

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

    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.scroll(), 1);
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.scroll(), 6);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.scroll(), 5);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.scroll(), 0);
    app.handle_key(key(KeyCode::Down));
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
fn handle_key_routes_slash_commands_and_overlays() {
    let mut app = App::new("gemini-4-hydrogen");
    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("hello")],
    });

    // /help adds Markdown message
    type_text(&mut app, "/help");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Markdown(msg)) if msg.contains("`/clear`")
    ));

    // /clear resets transcript and messages
    type_text(&mut app, "/clear");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.entries(), []);
    assert_eq!(app.messages(), []);

    // Custom command opens overlay and Esc dismisses it
    app.commands_mut().register("pick", "Pick an option", |_| {
        CommandEffect::OpenOverlay(Overlay::select(
            "Options",
            vec!["alpha".into(), "beta".into()],
        ))
    });
    type_text(&mut app, "/pick");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_some());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));

    // Open overlay directly and select an item
    app.open_overlay(Overlay::select("Pick", vec!["one".into(), "two".into()]));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.overlay().is_none());
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::Selected {
            index: 1,
            value: "two".into(),
        })
    );

    // /quit exits cleanly
    type_text(&mut app, "/quit");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Quit));
    assert!(app.should_quit());
}

#[test]
fn with_skills_submits_skill_prompt_when_idle_and_ignores_when_busy() {
    let temp = TempDir::new().expect("tempdir");
    let skill_dir = temp.path().join("review");
    std::fs::create_dir_all(&skill_dir).expect("create skill dir");
    std::fs::write(
        skill_dir.join(SKILL_FILENAME),
        indoc! {"
            ---
            name: review
            description: Review changes
            ---

            Check error handling.
        "},
    )
    .expect("write SKILL.md");

    let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
    let mut app = App::new("gemini-4-neon").with_skills(&skills);

    type_text(&mut app, "/review crates/ox-tui");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: indoc! {r#"
                <skill name="review">
                Check error handling.
                </skill>

                crates/ox-tui
            "#}
            .trim_end()
            .into(),
            attachments: Vec::new(),
        })
    );

    // Busy app ignores skill prompt submissions until the active turn completes.
    app.submit_user_message("in flight".into(), Vec::new());
    type_text(&mut app, "/review");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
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
fn subagent_status_upsert_remove_and_clear() {
    let mut app = App::new("gemini-4-hydrogen");
    assert_eq!(app.subagents(), []);

    app.upsert_subagent(SubagentStatus {
        id: "a1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("checking diff".into()),
    });
    app.upsert_subagent(SubagentStatus {
        id: "a2".into(),
        role: "tester".into(),
        state: SubagentState::Waiting,
    });
    assert_eq!(app.subagents().len(), 2);

    // Upsert updates existing entry in place without duplicating.
    app.upsert_subagent(SubagentStatus {
        id: "a1".into(),
        role: "reviewer".into(),
        state: SubagentState::Waiting,
    });
    assert_eq!(app.subagents().len(), 2);
    assert_eq!(app.subagents()[0].state, SubagentState::Waiting);

    assert!(app.remove_subagent("a1"));
    assert!(!app.remove_subagent("missing"));
    assert_eq!(app.subagents().len(), 1);
    assert_eq!(app.subagents()[0].id, "a2");

    app.clear_subagents();
    assert_eq!(app.subagents(), []);
}

#[test]
fn command_palette_opens_filters_and_executes_slash_and_key_actions() {
    let mut keymap = crate::input::keymap::Keymap::default();
    keymap.unbind_command(CommandId::Quit);
    keymap.bind(KeyChord::ctrl('q'), CommandId::Quit);

    let mut app = App::new("gemini-4-hydrogen").with_keymap(keymap);
    assert_eq!(
        app.keymap().chords_for(CommandId::Quit),
        [KeyChord::ctrl('q')]
    );

    // Open via Ctrl+Shift+P, filter to /help, and execute SlashCommand target.
    assert_eq!(
        app.handle_key(KeyEvent::new(
            KeyCode::Char('P'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )),
        None
    );
    assert!(matches!(app.overlay(), Some(Overlay::Palette { .. })));

    type_text(&mut app, "/help");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Markdown(md)) if md.contains("| `quit` | `Ctrl+Q` | Quit |")
    ));

    // Open via /palette, filter to open-editor key action, and execute KeyAction target.
    type_text(&mut app, "/palette");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Palette { .. })));

    type_text(&mut app, "Ctrl+G");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::OpenEditor)
    );
    assert!(app.overlay().is_none());
}

#[test]
fn fork_command_emits_action_when_idle_and_warns_when_busy() {
    let mut app = App::new("test-model")
        .with_messages(vec![Message::user("hello"), Message::assistant("hi there")]);
    assert_eq!(app.messages().len(), 2);
    assert_eq!(app.entries().len(), 2);

    type_text(&mut app, "/fork 0");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Fork(Some(0)))
    );

    _ = app.submit_user_message("in flight".into(), Vec::new());
    type_text(&mut app, "/fork");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("Cannot fork while the agent is busy.")
    ));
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

    // Left / h / Right / l navigate turns and clamp at bounds.
    assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    assert_eq!(selected(&app).0, 1);
    assert_eq!(app.handle_key(key(KeyCode::Char('h'))), None);
    assert_eq!(selected(&app).0, 0);
    assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    assert_eq!(selected(&app).0, 0);
    assert_eq!(app.handle_key(key(KeyCode::Right)), None);
    assert_eq!(selected(&app).0, 1);
    assert_eq!(app.handle_key(key(KeyCode::Char('l'))), None);
    assert_eq!(selected(&app).0, 2);

    // Up / k / Down / j scroll the fullscreen transcript.
    assert_eq!(app.handle_key(key(KeyCode::Up)), None);
    assert_eq!(app.handle_key(key(KeyCode::Char('k'))), None);
    assert_eq!(selected(&app).1, 2);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.handle_key(key(KeyCode::Char('j'))), None);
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
    assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Char('f'))),
        Some(AppAction::Fork(Some(1)))
    );
    assert!(app.fullscreen().is_none());
    assert_eq!(app.input(), "second turn");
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
fn shell_prefix_dispatches_single_and_double_bang_and_records_result() {
    let mut app = App::new("gemini-4-hydrogen");

    type_text(&mut app, "!echo hi");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: "echo hi".into(),
            inject: true,
        })
    );

    type_text(&mut app, "!!pwd");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: "pwd".into(),
            inject: false,
        })
    );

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
fn completion_popup_navigates_inserts_and_expands_inline_skills_on_submit() {
    let temp = TempDir::new().expect("tempdir");
    let skill_dir = temp.path().join("review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join(SKILL_FILENAME),
        indoc! {"
            ---
            name: review
            description: Review changes
            ---

            Check edge cases carefully.
        "},
    )
    .unwrap();
    let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
    let mut app = App::new("gemini-4-hydrogen").with_skills(&skills);

    type_text(&mut app, "please $rev");
    assert!(app.active_trigger().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "please $review ");
    assert!(app.active_trigger().is_none());

    type_text(&mut app, "$HOME");
    let Some(AppAction::Submit {
        text: submitted, ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected submit action");
    };
    assert!(submitted.contains(r#"<skill name="review">"#));
    assert!(submitted.contains("Check edge cases carefully."));
    assert!(submitted.ends_with("please $review $HOME"));
}

#[test]
fn shell_prefix_empty_and_inverted_default_and_popup_navigation_and_set_input() {
    let mut app = App::new("gemini-4-hydrogen");

    // Empty shell commands return None.
    for empty in ["!", "!!", "!   "] {
        app.set_input(empty.into());
        assert_eq!(app.handle_key(key(KeyCode::Enter)), None, "{empty:?}");
    }

    // shell_inject_default = false inverts `!` vs `!!`.
    let patch = TuiConfigPatch {
        input: Some(TuiInputPatch {
            triggers: Some(TuiTriggerPatch {
                shell_inject_default: Some(false),
                ..TuiTriggerPatch::default()
            }),
            ..TuiInputPatch::default()
        }),
        ..TuiConfigPatch::default()
    };
    let mut inverted =
        App::new("gemini-4-hydrogen").with_tui_config(resolve_tui_config(None, None, &patch));
    type_text(&mut inverted, "!echo local");
    assert_eq!(
        inverted.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: "echo local".into(),
            inject: false,
        })
    );
    type_text(&mut inverted, "!!echo inject");
    assert_eq!(
        inverted.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: "echo inject".into(),
            inject: true,
        })
    );

    // Completion popup Up/Down/Esc, non-blocking typing, and set_input clearing active_trigger.
    let mut popup_app = App::new("gemini-4-hydrogen");
    type_text(&mut popup_app, "/");
    assert!(popup_app.active_trigger().is_some());
    let first = popup_app.active_trigger().unwrap().selected;
    popup_app.handle_key(key(KeyCode::Down));
    assert_eq!(popup_app.active_trigger().unwrap().selected, first + 1);
    popup_app.handle_key(key(KeyCode::Up));
    assert_eq!(popup_app.active_trigger().unwrap().selected, first);
    // Non-blocking typing narrows the popup.
    popup_app.handle_key(key(KeyCode::Char('h')));
    assert_eq!(popup_app.input(), "/h");
    assert!(popup_app.active_trigger().is_some());
    // Esc dismisses the popup.
    popup_app.handle_key(key(KeyCode::Esc));
    assert!(popup_app.active_trigger().is_none());

    // Re-open popup then call set_input -> clears active_trigger cleanly without panic.
    popup_app.handle_key(key(KeyCode::Char('e')));
    assert!(popup_app.active_trigger().is_some());
    popup_app.set_input("x".into());
    assert!(popup_app.active_trigger().is_none());
    assert_eq!(
        popup_app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Submit {
            text: "x".into(),
            attachments: Vec::new()
        })
    );
}

#[test]
fn copy_command_copies_last_assistant_message_or_reports_empty() {
    let mut app = App::new("test-model");
    app.set_input("/copy".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Nothing to copy yet".into()))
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
    let mut app = App::new("test-model");
    app.set_input("/copy code".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("No code blocks found".into()))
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
    let mut app = App::new("test-model");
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
            "Code block #9 not found (available: 1..=2)".into()
        ))
    );

    app.set_input("/copy code".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select { title, items, .. })
            if title == "Copy code block"
                && items.len() == 2
                && items[0].contains("[rust]")
                && items[0].contains("fn one() {}")
                && items[0].contains("(1 line)")
                && items[1].contains("[python]")
                && items[1].contains("print(2)")
                && items[1].contains("(2 lines)")
    ));

    // Move selection to second block and confirm.
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::CopyToClipboard("print(2)\nprint(3)\n".into()))
    );
    assert!(app.overlay().is_none());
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
fn compact_command_dispatches_when_idle_and_rejects_when_busy() {
    let mut app = App::new("test-model");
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

    app.submit_user_message("working".into(), Vec::new());
    app.set_input("/compact".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Cannot compact while the agent is busy.".into()
        ))
    );
}

#[test]
fn clear_command_rejects_when_busy() {
    let mut app = App::new("test-model");
    app.submit_user_message("working".into(), Vec::new());
    let entry_count = app.entries().len();

    app.set_input("/clear".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.entries().len(), entry_count + 1);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Cannot clear transcript while the agent is busy.".into()
        ))
    );
}

#[test]
fn compacted_event_and_clear_transcript_reset_latest_context_tokens() {
    let mut app = App::new("test-model");
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 12_000,
        output_tokens: 500,
        cache_read_tokens: 3_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 15_500);

    app.apply_agent_event(AgentEvent::Compacted {
        before_messages: 12,
        after_messages: 4,
        summary_chars: 256,
        trigger: CompactionTrigger::Auto,
    });
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Compacted context (auto): 12 -> 4 messages (256 chars summary)".into()
        ))
    );

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 4_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 4_000);

    app.set_input("/clear".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.latest_context_tokens(), 0);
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
fn unbound_keybinding_ignores_former_default_and_shows_no_palette_shortcut() {
    let toml_src = format!(r#""{}" = []"#, CommandId::ToggleExpand.name());
    let cfg: ox_core::config::KeybindingsConfig =
        toml::from_str(&toml_src).expect("parse unbound keybinding");
    let keymap = crate::Keymap::from_config(&cfg).expect("build keymap with unbound action");
    let mut app = App::new("test-model").with_keymap(keymap);

    assert!(!app.expanded());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        None
    );
    assert!(!app.expanded());

    app.open_palette();
    let Some(Overlay::Palette { entries, .. }) = app.overlay() else {
        panic!("expected palette overlay");
    };
    let entry = entries
        .iter()
        .find(|entry| {
            entry.target == crate::input::overlay::PaletteTarget::KeyAction(CommandId::ToggleExpand)
        })
        .expect("toggle_expand palette entry");
    assert_eq!(entry.shortcut, None);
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
fn resume_picker_filter_scope_navigation_rename_delete_and_esc_precedence() {
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-cur", "Current Auth Fix", "claude-sonnet", "/repo/ox")
            .unwrap();
        guard
            .append_message("s-cur", &ox_core::message::Message::user("fix auth"))
            .unwrap();
        guard
            .create_session("s-other", "Other Repo", "gemini-flash", "/repo/other")
            .unwrap();
        guard
            .create_session("s-peer", "TUI Polish", "claude-sonnet", "/repo/ox")
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/repo/ox")
        .with_session_id("s-cur")
        .with_session_store(Arc::clone(&store));

    // /resume <id> switches directly without opening fullscreen.
    type_text(&mut app, "/resume s-peer");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SwitchSession("s-peer".into()))
    );
    assert!(app.fullscreen().is_none());

    // /resume opens fullscreen picker scoped to current folder (2 sessions).
    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(!state.all_projects);
    assert_eq!(state.filtered_sessions(app.cwd()).len(), 2);

    // Tab toggles to All Projects (3 sessions).
    app.handle_key(key(KeyCode::Tab));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.all_projects);
    assert_eq!(state.filtered_sessions(app.cwd()).len(), 3);

    // Type query "other" -> filters to s-other.
    type_text(&mut app, "other");
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    let filtered = state.filtered_sessions(app.cwd());
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "s-other");

    // Ctrl+R inline rename -> append "!" and Enter commits to store.
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('!')));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get_session("s-other")
            .unwrap()
            .unwrap()
            .title,
        "Other Repo!"
    );

    // Ctrl+D on non-active session opens inline confirmation; 'y' deletes it.
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('y')));
    assert!(
        store
            .lock()
            .unwrap()
            .get_session("s-other")
            .unwrap()
            .is_none()
    );

    // Esc clears non-empty query first, then closes fullscreen on second Esc.
    app.handle_key(key(KeyCode::Esc));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume after clearing query");
    };
    assert_eq!(state.query, "");

    // Ctrl+D on active session is blocked with a notice.
    type_text(&mut app, "s-cur");
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.confirm_delete.is_none());
    assert!(
        state
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("active"))
    );

    // Clear query, then Esc closes fullscreen.
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.fullscreen().is_none());
}

#[test]
fn resume_picker_guards_missing_store_and_busy_state() {
    // Without a session store, /resume reports unavailable.
    let mut no_store_app = App::new("claude-sonnet");
    type_text(&mut no_store_app, "/resume");
    assert_eq!(no_store_app.handle_key(key(KeyCode::Enter)), None);
    assert!(no_store_app.fullscreen().is_none());
    assert!(matches!(
        no_store_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("no session store configured")
    ));

    // While busy, both /resume and open_resume_picker are blocked.
    let mut busy_app = App::new("claude-sonnet");
    busy_app.submit_user_message("working".into(), Vec::new());
    busy_app.open_resume_picker(Vec::new());
    assert!(busy_app.fullscreen().is_none());
    assert!(matches!(
        busy_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("busy")
    ));
    busy_app.open_resume_from_store();
    assert!(busy_app.fullscreen().is_none());
}

#[test]
fn resume_picker_paging_preview_fork_and_cancel_paths() {
    // Populate 7 sessions in-memory, including multi-line messages for preview formatting.
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        for idx in 1..=7 {
            let id = format!("s-{idx}");
            let title = format!("Session {idx}");
            guard
                .create_session(&id, &title, "claude-sonnet", "/repo/ox")
                .unwrap();
        }
        guard
            .append_message(
                "s-7",
                &ox_core::message::Message::user("line one\nline two"),
            )
            .unwrap();
        guard
            .append_message(
                "s-7",
                &ox_core::message::Message::assistant("reply one\nreply two"),
            )
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/repo/ox")
        .with_session_id("s-1")
        .with_session_store(Arc::clone(&store));

    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    // Filter to s-7 so preview deterministically loads its multi-line messages.
    type_text(&mut app, "s-7");
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.preview_lines.iter().any(|l| l == "You: line one"));
    assert!(state.preview_lines.iter().any(|l| l == "  line two"));
    assert!(
        state
            .preview_lines
            .iter()
            .any(|l| l == "Assistant: reply one")
    );
    assert!(state.preview_lines.iter().any(|l| l == "  reply two"));

    // Clear query to restore all 7 sessions before paging.
    app.handle_key(key(KeyCode::Esc));

    // PageDown / PageUp / Down / Up navigation.
    app.handle_key(key(KeyCode::PageDown));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 5);

    app.handle_key(key(KeyCode::Down));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 6);

    app.handle_key(key(KeyCode::Up));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 5);

    app.handle_key(key(KeyCode::PageUp));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.selected, 0);

    // Ctrl+E toggles show_preview on and off.
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.show_preview);
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(!state.show_preview);
}

#[test]
fn resume_picker_rename_delete_cancel_and_fork() {
    let store = Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-1", "Session 1", "claude-sonnet", "/repo/ox")
            .unwrap();
        guard
            .create_session("s-7", "Session 7", "claude-sonnet", "/repo/ox")
            .unwrap();
    }

    let mut app = App::new("claude-sonnet")
        .with_cwd("/repo/ox")
        .with_session_id("s-1")
        .with_session_store(Arc::clone(&store));

    type_text(&mut app, "/resume");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut app, "s-7");

    // Ctrl+R rename cancel (Esc) and empty-title no-op (Backspace all + Enter).
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Esc));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.renaming.is_none());

    let orig_title = state
        .selected_session(app.cwd())
        .expect("selected session")
        .title
        .clone();
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    for _ in 0..orig_title.len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    app.handle_key(key(KeyCode::Enter));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(
        state
            .selected_session(app.cwd())
            .expect("selected session")
            .title,
        orig_title
    );

    // Ctrl+D delete cancel via 'n' and via Esc.
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Char('n')));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.confirm_delete.is_none());

    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    app.handle_key(key(KeyCode::Esc));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert!(state.confirm_delete.is_none());

    // Backspace removes the last character of the active query ("s-7" -> "s-").
    app.handle_key(key(KeyCode::Backspace));
    let Some(FullscreenMode::Resume(state)) = app.fullscreen() else {
        panic!("expected FullscreenMode::Resume");
    };
    assert_eq!(state.query, "s-");

    // Ctrl+F emits ForkSession and exits fullscreen.
    let expected_id = state
        .selected_session(app.cwd())
        .expect("selected session")
        .id
        .clone();
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
        Some(AppAction::ForkSession(expected_id))
    );
    assert!(app.fullscreen().is_none());
}
