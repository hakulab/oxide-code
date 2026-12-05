use std::sync::Arc;

use crossterm::event::KeyCode;
use indoc::indoc;
use tempfile::TempDir;

use ox_core::agent::AgentEvent;
use ox_core::message::Message;
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};

use super::super::{App, AppAction, TranscriptEntry};
use crate::input::overlay::Overlay;
use crate::style::config::{TuiConfigPatch, TuiInputPatch, TuiTriggerPatch, resolve_tui_config};

use super::{key, type_text};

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
