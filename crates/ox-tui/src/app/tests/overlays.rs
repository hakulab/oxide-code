use std::sync::Arc;

use crossterm::event::KeyCode;
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::Message;
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use tempfile::TempDir;

use super::super::{AppAction, TranscriptEntry};
use super::{ctrl, key, shift, test_app, type_text};
use crate::input::command::CommandEffect;
use crate::input::keymap::{CommandId, KeyChord};
use crate::input::overlay::{Overlay, OverlayOutcome};

#[test]
fn handle_key_routes_slash_commands_and_overlays() {
    let mut app = test_app();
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

    let mut app = test_app().with_keymap(keymap);
    assert_eq!(
        app.keymap().chords_for(CommandId::Quit),
        [KeyChord::ctrl('q')]
    );

    // Open via Ctrl+Shift+P, filter to /help, and execute SlashCommand target.
    assert_eq!(app.handle_key(ctrl(shift('P'))), None);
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
    let cfg: crate::KeybindingsConfig =
        toml::from_str(&toml_src).expect("parse unbound keybinding");
    let keymap = crate::Keymap::from_config(&cfg).expect("build keymap with unbound action");
    let mut app = test_app().with_keymap(keymap);

    assert!(!app.expanded());
    assert_eq!(app.handle_key(ctrl('o')), None);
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
    use ox_core::agent::PermissionHandler;
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
    use ox_core::permissions::{PermissionGateContext, evaluate_tool_permission};
    use serde_json::json;

    use crate::permissions::permission_channel;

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
                session_id: Some("session-1"),
                hooks: &hooks,
                handler: Some(handler.as_ref()),
            };
            evaluate_tool_permission(&ctx, "bash", &args, None)
                .await
                .decision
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

#[tokio::test]
async fn compaction_confirm_overlay_approves_declines_queues_and_cancels() {
    use ox_core::agent::{CompactionConfirmContext, CompactionConfirmHandler as _};

    use crate::compaction::compaction_confirm_channel;

    let (handler, mut rx) = compaction_confirm_channel();
    let ctx = CompactionConfirmContext {
        context_tokens: 85_000,
        context_window: 100_000,
        threshold_tokens: 80_000,
        messages_to_compact: 12,
        total_messages: 16,
    };

    let mut app = test_app();

    // 1. Default selection is `No`, pressing `y` approves.
    let h1 = Arc::clone(&handler);
    let c1 = ctx.clone();
    let ask1 = tokio::spawn(async move { h1.confirm(&c1).await });
    let req1 = rx.recv().await.expect("receive confirm 1");
    app.enqueue_compaction_request(req1);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Confirm {
            title,
            selected: false,
            ..
        }) if title == "Compact Context?"
    ));

    // Queue a second request while the first overlay is open.
    let h2 = Arc::clone(&handler);
    let c2 = ctx.clone();
    let ask2 = tokio::spawn(async move { h2.confirm(&c2).await });
    let req2 = rx.recv().await.expect("receive confirm 2");
    app.enqueue_compaction_request(req2);

    assert_eq!(app.handle_key(key(KeyCode::Char('y'))), None);
    assert!(ask1.await.expect("join ask1"));

    // Second request is promoted automatically. Pressing Enter accepts default `No` and pushes notice.
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Confirm {
            title,
            selected: false,
            ..
        }) if title == "Compact Context?"
    ));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(!ask2.await.expect("join ask2"));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "Skipped automatic compaction."
    ));

    // 3. Cancel pending compaction confirms declines and closes the overlay.
    let h3 = Arc::clone(&handler);
    let ask3 = tokio::spawn(async move { h3.confirm(&ctx).await });
    let req3 = rx.recv().await.expect("receive confirm 3");
    app.enqueue_compaction_request(req3);
    assert!(app.overlay().is_some());
    app.cancel_pending_compaction_confirms();
    assert!(app.overlay().is_none());
    assert!(!ask3.await.expect("join ask3"));
}

#[tokio::test]
async fn compaction_confirm_queues_behind_permission_and_handles_esc_and_interrupt() {
    use ox_core::agent::{
        CompactionConfirmContext, CompactionConfirmHandler as _, PermissionHandler as _,
    };
    use ox_core::hooks::PermissionDecision;
    use serde_json::json;

    use crate::compaction::compaction_confirm_channel;
    use crate::permissions::permission_channel;

    let (perm_handler, mut perm_rx) = permission_channel();
    let (compact_handler, mut compact_rx) = compaction_confirm_channel();
    let ctx = CompactionConfirmContext {
        context_tokens: 85_000,
        context_window: 100_000,
        threshold_tokens: 80_000,
        messages_to_compact: 10,
        total_messages: 14,
    };

    let mut app = test_app();
    app.submit_user_message("keep this".into(), Vec::new());
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("keep this")],
    });
    let initial_messages = app.messages().to_vec();

    let perm_task = tokio::spawn(async move {
        perm_handler
            .check("bash", &json!({ "command": "ls" }), None)
            .await
    });
    let perm_req = perm_rx.recv().await.expect("receive permission prompt");
    app.enqueue_permission_request(perm_req);

    let h1 = Arc::clone(&compact_handler);
    let c1 = ctx.clone();
    let ask1 = tokio::spawn(async move { h1.confirm(&c1).await });
    let req1 = compact_rx.recv().await.expect("receive compaction confirm");
    app.enqueue_compaction_request(req1);

    assert!(matches!(
        app.overlay(),
        Some(Overlay::Permission { title, .. }) if title == "Permission Required"
    ));

    assert_eq!(app.handle_key(key(KeyCode::Char('y'))), None);
    assert_eq!(
        perm_task.await.expect("join permission"),
        PermissionDecision::Allow
    );
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Confirm { title, .. }) if title == "Compact Context?"
    ));

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(!ask1.await.expect("join ask1"));
    assert!(app.overlay().is_none());
    assert_eq!(app.messages(), initial_messages.as_slice());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "Skipped automatic compaction."
    ));

    let h2 = Arc::clone(&compact_handler);
    let ask2 = tokio::spawn(async move { h2.confirm(&ctx).await });
    let req2 = compact_rx
        .recv()
        .await
        .expect("receive second compaction confirm");
    app.enqueue_compaction_request(req2);
    assert!(app.overlay().is_some());

    app.interrupt_active_turn();
    assert!(app.overlay().is_none());
    assert!(!ask2.await.expect("join ask2"));
    assert_eq!(app.messages(), initial_messages.as_slice());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "Interrupted."
    ));
}
