use std::sync::Arc;

use crossterm::event::KeyCode;
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, PermissionHandler};
use ox_core::client::StopReason;
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use ox_core::message::Message;
use ox_core::permissions::{
    PermissionGateContext, PermissionRequest, SessionMode, evaluate_tool_permission,
};
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use serde_json::json;
use tempfile::TempDir;

use super::super::{AppAction, TranscriptEntry};
use super::{ctrl, key, shift, test_app, type_text};
use crate::input::command::CommandEffect;
use crate::input::keymap::{CommandId, KeyChord};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::permissions::permission_channel;

#[test]
fn handle_key_routes_slash_commands_and_overlays() {
    let mut app = test_app();
    app.submit_user_message("hello".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("hello")],
    });

    type_text(&mut app, "/help");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Markdown(msg)) if msg.contains("`/clear`")
    ));

    type_text(&mut app, "/clear");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.entries(), []);
    assert_eq!(app.messages(), []);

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

    type_text(&mut app, "/quit");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Quit));
    assert!(app.should_quit());
}

#[test]
fn command_palette_opens_filters_and_executes_slash_and_key_actions() {
    let mut keymap = crate::input::keymap::Keymap::default();
    keymap.unbind_command(CommandId::Quit);
    keymap.bind(KeyChord::ctrl('q'), CommandId::Quit);

    let mut app = test_app().with_keymap(keymap);
    assert_eq!(
        app.keymap().chords_for(CommandId::Quit),
        [KeyChord::ctrl('q')]
    );

    assert_eq!(app.handle_key(ctrl(shift('P'))), None);
    assert!(matches!(app.overlay(), Some(Overlay::Palette { .. })));

    type_text(&mut app, "/help");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::Markdown(md)) if md.contains("| `quit` | `Ctrl+Q` | Quit |")
    ));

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
    let cfg: crate::KeybindingsConfig =
        toml::from_str(&toml_src).expect("parse unbound keybinding");
    let keymap = crate::Keymap::from_config(&cfg).expect("build keymap with unbound action");
    let mut app = test_app().with_keymap(keymap);

    assert!(!app.expanded());
    assert_eq!(app.handle_key(ctrl('o')), None);
    assert!(!app.expanded());

    app.open_palette();
    let Some(Overlay::Palette { list, .. }) = app.overlay() else {
        panic!("expected palette overlay");
    };
    let entry = list
        .items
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
    let mut app = test_app().with_skills(&skills);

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

#[tokio::test]
async fn permission_overlay_allows_and_denies_without_caching_allowlists() {
    let temp = TempDir::new().expect("create temp dir");
    let (handler, mut perm_rx) = permission_channel();
    let handler_ref: Arc<dyn PermissionHandler> = handler;

    let hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::PermissionRequest,
        matchers: vec!["bash".into()],
        command: vec![
            "sh".into(),
            "-c".into(),
            r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm shell"}}\n'"#
                .into(),
        ],
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }]);

    let mut app = test_app().with_session_id("session-1");
    let spawn_check = |args: serde_json::Value| {
        let cwd = temp.path().to_path_buf();
        let hooks = hooks.clone();
        let handler = Arc::clone(&handler_ref);
        tokio::spawn(async move {
            let ctx = PermissionGateContext {
                cwd: &cwd,
                trusted: None,
                session_id: Some("session-1"),
                session_mode: SessionMode::Auto,
                hooks: &hooks,
                handler: Some(handler.as_ref()),
            };
            let request = PermissionRequest::new("bash", &args);
            evaluate_tool_permission(&ctx, &request).await.decision
        })
    };

    let first_task = spawn_check(json!({ "command": "cargo test" }));
    app.enqueue_permission_request(perm_rx.recv().await.expect("first permission prompt"));
    app.handle_key(key('y'));
    assert_eq!(
        first_task.await.expect("first check"),
        PermissionDecision::Allow
    );

    let repeat_task = spawn_check(json!({ "command": "cargo test" }));
    app.enqueue_permission_request(perm_rx.recv().await.expect("repeat call still prompts"));
    app.handle_key(key('n'));
    assert_eq!(
        repeat_task.await.expect("repeat check"),
        PermissionDecision::Deny
    );

    let dismissed_task = spawn_check(json!({ "command": "cargo check" }));
    app.enqueue_permission_request(perm_rx.recv().await.expect("third permission prompt"));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(
        dismissed_task.await.expect("dismissed check"),
        PermissionDecision::Deny
    );
}

#[test]
fn bare_plugin_command_opens_status_overlay_reloads_and_closes() {
    let mut app = test_app();
    app.mark_plugin_unavailable("broken");

    type_text(&mut app, "/plugin");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));

    assert_eq!(
        app.handle_key(key('r')),
        Some(AppAction::ReloadPlugin("broken".into()))
    );
    assert!(
        matches!(app.overlay(), Some(Overlay::Inspector(_))),
        "pressing r should keep the plugin inspector overlay open so restart progress updates live"
    );
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::InspectorAction {
            action_id: "restart",
            item_id: Some("plugin:broken".into()),
        })
    );

    assert_eq!(app.handle_key(key('R')), Some(AppAction::ReloadPlugins));
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::InspectorAction {
            action_id: "reload_all",
            item_id: None,
        })
    );

    assert_eq!(app.handle_key(key('q')), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));

    app.open_plugin_status_overlay();
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
    app.submit_user_message("busy".into(), Vec::new());
    assert_eq!(app.handle_key(key('R')), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("Cannot reload plugins while the agent is busy.")
    ));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
}
