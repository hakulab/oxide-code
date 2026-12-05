use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use tempfile::TempDir;

use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::Message;
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};

use super::super::{App, AppAction, TranscriptEntry};
use crate::input::command::CommandEffect;
use crate::input::keymap::{CommandId, KeyChord};
use crate::input::overlay::{Overlay, OverlayOutcome};

use super::{key, type_text};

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
