use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, PermissionHandler, SteeringMode};
use ox_core::client::StopReason;
use ox_core::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport};
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use ox_core::message::Message;
use ox_core::permissions::{
    PermissionGateContext, PermissionRequest, SessionMode, evaluate_tool_permission,
};
use ox_core::skills::SkillRegistry;
use ox_core::subagent::TeammateState;
use ox_core::test_support::SessionSeed;
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use serde_json::json;
use tempfile::TempDir;

use super::super::overlay::format_permission_arguments;
use super::super::{
    App, AppAction, PERMISSION_GUARD_WINDOW, PERMISSION_TYPING_RECENCY, TranscriptEntry,
};
use super::{alt, ctrl, key, shift, test_app, test_app_with_sessions, type_text};
use crate::input::command::{CommandEffect, LocalEffect};
use crate::input::inspector::{InspectorActionKind, InspectorStatus};
use crate::input::keymap::{CommandId, KeyChord, KeybindingsConfig, Keymap};
use crate::input::overlay::{HelpSource, Overlay, OverlayOutcome, PermissionChoice};
use crate::input::trigger::ActiveTrigger;
use crate::notices::NoticeSeverity;
use crate::permissions::{PendingPermissionRequest, permission_channel};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::style::config::{InputBorderStyle, TuiConfig};
use crate::style::theme::Theme;
use crate::test_support::{
    buffer_text, enqueue_bash_permission, enqueue_permission, spawn_subagent_event,
    write_test_skill,
};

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
    assert!(matches!(app.overlay(), Some(Overlay::Help { .. })));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());

    type_text(&mut app, "/clear");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Clear));
    app.clear_transcript();
    assert_eq!(app.entries(), []);
    assert_eq!(app.messages(), []);

    app.commands_mut().register("pick", "Pick an option", |_| {
        CommandEffect::Local(LocalEffect::OpenOverlay(Overlay::select(
            "Options",
            vec!["alpha".into(), "beta".into()],
        )))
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
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Help { list, .. }) if list.items.iter().any(|entry| {
            entry.name == "quit" && entry.shortcut.as_deref() == Some("Ctrl+Q")
        })
    ));
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());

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
    let cfg: crate::input::keymap::KeybindingsConfig =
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
    let (_temp, skills) = review_skill_registry();
    let mut app = test_app().with_skills(&skills);

    type_text(&mut app, "please $rev");
    assert!(app.active_trigger().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "please $review ");
    assert!(app.active_trigger().is_none());

    type_text(&mut app, "$HOME");
    let Some(AppAction::Submit {
        content,
        loaded_skills,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected submit action");
    };
    assert_eq!(loaded_skills, vec!["review"]);
    assert_eq!(content.len(), 1);
    let ox_core::message::ContentBlock::Text { text: submitted } = &content[0] else {
        panic!("expected combined skill and prompt text block");
    };
    assert!(submitted.contains(r#"<skill name="review">"#));
    assert!(submitted.contains("Check edge cases carefully."));
    assert!(submitted.ends_with("\n\nplease $review $HOME"));
}

#[test]
fn completion_popup_completes_and_expands_inline_skill_after_cjk_text() {
    let (_temp, skills) = review_skill_registry();
    let mut app = test_app().with_skills(&skills);

    type_text(&mut app, "用$rev");
    let trigger = app.active_trigger().expect("cjk inline skill trigger");
    assert_eq!(trigger.prefix, '$');
    assert_eq!(trigger.start_byte, "用".len());
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "用$review ");
    assert!(app.active_trigger().is_none());

    type_text(&mut app, "检查");
    let Some(AppAction::Submit {
        content,
        loaded_skills,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected submit action");
    };
    assert_eq!(loaded_skills, vec!["review"]);
    let [ox_core::message::ContentBlock::Text { text: submitted }] = content.as_slice() else {
        panic!("expected single text block, got {content:?}");
    };
    assert!(submitted.contains(r#"<skill name="review">"#));
    assert!(submitted.contains("Check edge cases carefully."));
    assert!(submitted.ends_with("用$review 检查"));

    let mut mid_app = test_app().with_skills(&skills);
    type_text(&mut mid_app, "用$rev检查");
    assert_eq!(mid_app.handle_key(key(KeyCode::Left)), None);
    assert_eq!(mid_app.handle_key(key(KeyCode::Left)), None);
    let mid_trigger = mid_app
        .active_trigger()
        .expect("mid-text cjk inline skill trigger");
    assert_eq!(mid_trigger.prefix, '$');
    assert_eq!(mid_trigger.start_byte, "用".len());
    assert_eq!(mid_trigger.end_byte, "用$rev".len());
    assert_eq!(mid_app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(mid_app.input(), "用$review 检查");
    assert_eq!(mid_app.cursor(), "用$review ".len());

    let mut exact_app = test_app().with_skills(&skills);
    type_text(&mut exact_app, "用$review");
    let exact_trigger = exact_app
        .active_trigger()
        .expect("exact-match cjk inline skill trigger");
    assert_eq!(
        exact_trigger
            .selected_candidate()
            .map(|candidate| candidate.insert_text.as_str()),
        Some("$review")
    );
    let Some(AppAction::Submit { content, .. }) = exact_app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected submit action on exact-match enter");
    };
    let [
        ox_core::message::ContentBlock::Text {
            text: exact_submitted,
        },
    ] = content.as_slice()
    else {
        panic!("expected single text block, got {content:?}");
    };
    assert!(exact_submitted.contains(r#"<skill name="review">"#));
    assert!(exact_submitted.ends_with("用$review"));

    let mut direct_app = test_app().with_skills(&skills);
    type_text(&mut direct_app, "用$review检查");
    let Some(AppAction::Submit { content, .. }) = direct_app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected direct submit action");
    };
    let [
        ox_core::message::ContentBlock::Text {
            text: direct_submitted,
        },
    ] = content.as_slice()
    else {
        panic!("expected single text block, got {content:?}");
    };
    assert!(direct_submitted.contains(r#"<skill name="review">"#));
    assert!(direct_submitted.ends_with("用$review检查"));
}

#[test]
fn completion_popup_caches_and_replaces_cjk_file_trigger() {
    fn labels(trigger: &ActiveTrigger) -> Vec<&str> {
        trigger
            .candidates
            .iter()
            .map(|candidate| candidate.label.as_str())
            .collect()
    }

    let temp = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).expect("create src");
    std::fs::write(temp.path().join("src/main.rs"), "fn main() {}").expect("write main.rs");

    let mut app = test_app().with_cwd(temp.path().display().to_string());
    type_text(&mut app, "看@m");
    let trigger = app.active_trigger().expect("cjk file trigger");
    assert_eq!(trigger.prefix, '@');
    assert_eq!(trigger.start_byte, "看".len());
    assert_eq!(labels(trigger), vec!["src/main.rs"]);

    std::fs::write(temp.path().join("src/matrix.rs"), "pub fn m() {}").expect("write matrix.rs");
    type_text(&mut app, "a");
    let cached = app
        .active_trigger()
        .expect("cached cjk file trigger after typing");
    assert_eq!(labels(cached), vec!["src/main.rs"]);

    type_text(&mut app, "z");
    assert!(app.active_trigger().is_none());
    assert_eq!(app.handle_key(key(KeyCode::Backspace)), None);
    let restored = app
        .active_trigger()
        .expect("cached cjk file trigger restored after backspace");
    assert_eq!(labels(restored), vec!["src/main.rs"]);

    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "看@src/main.rs ");
    assert!(app.active_trigger().is_none());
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
            "printf".into(),
            r"%s\n".into(),
            r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm shell"}}"#.into(),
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
                user_prompt: None,
                model: None,
                provider: None,
                cancel: None,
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

#[tokio::test]
async fn permission_overlay_session_choices_cache_and_auto_resolve_queued_requests() {
    let (handler, mut perm_rx) = permission_channel();
    let cache = handler.session_cache();
    let mut app = test_app().with_permission_cache(cache);

    let first_task = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let args = json!({ "command": "cargo test --lib" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        })
    };
    let queued_task = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let args = json!({ "command": "cargo test --doc" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        })
    };

    app.enqueue_permission_request(perm_rx.recv().await.expect("first prompt"));
    app.enqueue_permission_request(perm_rx.recv().await.expect("queued prompt"));
    app.handle_key(key('a'));

    assert_eq!(
        first_task.await.expect("first task"),
        PermissionDecision::Allow
    );
    assert_eq!(
        queued_task.await.expect("queued task auto-resolved"),
        PermissionDecision::Allow
    );
    assert!(app.overlay().is_none());

    let cached_hit = handler
        .check(&PermissionRequest::new(
            "bash",
            &json!({ "command": "cargo test --workspace" }),
        ))
        .await;
    assert_eq!(cached_hit, PermissionDecision::Allow);

    let deny_task = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let args = json!({ "command": "rm -rf /tmp/demo" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        })
    };
    app.enqueue_permission_request(perm_rx.recv().await.expect("deny prompt"));
    app.handle_key(key('d'));
    assert_eq!(
        deny_task.await.expect("deny task"),
        PermissionDecision::Deny
    );
    assert_eq!(
        handler
            .check(&PermissionRequest::new(
                "bash",
                &json!({ "command": "rm /tmp/other" }),
            ))
            .await,
        PermissionDecision::Deny
    );

    app.clear_permission_cache();
    let after_clear = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let args = json!({ "command": "cargo test" });
            handler.check(&PermissionRequest::new("bash", &args)).await
        })
    };
    app.enqueue_permission_request(perm_rx.recv().await.expect("prompt after clear"));
    app.handle_key(key('n'));
    assert_eq!(
        after_clear.await.expect("after clear"),
        PermissionDecision::Deny
    );
}

#[tokio::test]
async fn permission_bypass_session_cache_prompts_on_enqueue_and_queue_promotion() {
    let (handler, mut perm_rx) = permission_channel();
    let cache = handler.session_cache();
    let edit_args = json!({ "path": "src/lib.rs" });
    assert!(cache.record(
        &PermissionRequest::new("edit", &edit_args),
        PermissionDecision::Allow
    ));
    let mut app = test_app().with_permission_cache(cache);

    // 1. Direct enqueue with bypass_session_cache: true must prompt instead of auto-approving.
    let direct_task = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let args = json!({ "path": ".git/hooks/pre-commit" });
            handler
                .check(&PermissionRequest::new("edit", &args).with_bypass_session_cache(true))
                .await
        })
    };
    app.enqueue_permission_request(perm_rx.recv().await.expect("direct bypass prompt"));
    assert!(
        app.has_active_permission_overlay(),
        "bypass_session_cache request must open overlay even when edit is cached"
    );

    // 2. Queued bypass_session_cache request promoted after first prompt must also open overlay.
    let queued_task = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            let args = json!({ "path": ".ox/guard.toml" });
            handler
                .check(&PermissionRequest::new("edit", &args).with_bypass_session_cache(true))
                .await
        })
    };
    app.enqueue_permission_request(perm_rx.recv().await.expect("queued bypass prompt"));

    app.handle_key(key('n'));
    assert_eq!(direct_task.await.expect("direct"), PermissionDecision::Deny);
    assert!(
        app.has_active_permission_overlay(),
        "promoted bypass_session_cache request must open overlay instead of auto-approving"
    );

    app.handle_key(key('y'));
    assert_eq!(
        queued_task.await.expect("queued"),
        PermissionDecision::Allow
    );
    assert!(!app.has_active_permission_overlay());
}

#[test]
fn permission_typing_guard_allows_immediate_hotkeys_when_idle_submitted_or_stale() {
    let t0 = Instant::now();

    let mut idle_app = test_app();
    idle_app.set_task_clock_override(Some(t0));
    let mut rx = enqueue_bash_permission(&mut idle_app, "echo hi");

    assert!(!idle_app.is_permission_guard_active(t0));
    assert_eq!(idle_app.handle_key_at(key('y'), t0), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut submitted_app = test_app();
    submitted_app.set_task_clock_override(Some(t0));
    _ = submitted_app.handle_key_at(key('h'), t0);
    _ = submitted_app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(50));
    let t_open = t0 + Duration::from_millis(100);
    submitted_app.set_task_clock_override(Some(t_open));
    let mut rx = enqueue_bash_permission(&mut submitted_app, "echo hi");

    assert!(!submitted_app.is_permission_guard_active(t_open));
    assert_eq!(submitted_app.handle_key_at(key('y'), t_open), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut stale_app = test_app();
    stale_app.set_task_clock_override(Some(t0));
    _ = stale_app.handle_key_at(key('h'), t0);
    let t_stale = t0 + PERMISSION_TYPING_RECENCY;
    stale_app.set_task_clock_override(Some(t_stale));
    let mut rx = enqueue_bash_permission(&mut stale_app, "echo hi");

    assert!(!stale_app.is_permission_guard_active(t_stale));
    assert_eq!(stale_app.handle_key_at(key('n'), t_stale), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Deny));
}

#[test]
fn permission_typing_guard_absorbs_decision_and_nav_keys_then_unlocks_at_expiry() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('a'), t0);

    let t_open = t0 + Duration::from_millis(200);
    app.set_task_clock_override(Some(t_open));
    let mut rx = enqueue_bash_permission(&mut app, "rm -rf /tmp/demo");

    assert!(app.is_permission_guard_active(t_open));
    assert_eq!(
        app.permission_guard_expiry(),
        Some(t_open + PERMISSION_GUARD_WINDOW)
    );

    for (offset_ms, key_event) in [
        (50, key('y')),
        (100, key('a')),
        (150, key('n')),
        (200, key('d')),
        (250, key(KeyCode::Enter)),
        (300, key(KeyCode::Esc)),
        (350, key(KeyCode::Tab)),
        (400, key(KeyCode::Right)),
        (450, key(KeyCode::Down)),
    ] {
        let t = t_open + Duration::from_millis(offset_ms);
        assert_eq!(
            app.handle_key_at(key_event, t),
            None,
            "offset_ms={offset_ms}, key={key_event:?}: guarded key must not emit an AppAction"
        );
        assert!(
            app.has_active_permission_overlay(),
            "offset_ms={offset_ms}, key={key_event:?}: permission overlay must stay open"
        );
        assert!(
            matches!(
                app.overlay(),
                Some(Overlay::Permission {
                    selected: PermissionChoice::AllowOnce,
                    ..
                })
            ),
            "offset_ms={offset_ms}, key={key_event:?}: selected choice must stay AllowOnce while guarded"
        );
        assert_eq!(
            rx.try_recv().ok(),
            None,
            "offset_ms={offset_ms}, key={key_event:?}: guarded key must not resolve permission"
        );
        assert_eq!(
            app.permission_guard_expiry(),
            Some(t_open + PERMISSION_GUARD_WINDOW),
            "offset_ms={offset_ms}, key={key_event:?}: decision/nav key must not extend guard"
        );
    }

    let t_unlock = t_open + PERMISSION_GUARD_WINDOW;
    assert!(!app.is_permission_guard_active(t_unlock));

    assert_eq!(app.handle_key_at(key('x'), t_unlock), None);
    assert_eq!(app.permission_guard_expiry(), None);
    assert!(app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), None);

    assert_eq!(app.handle_key_at(key(KeyCode::Enter), t_unlock), None);
    assert!(!app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_extends_on_continued_non_decision_typing_burst() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('h'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let mut rx = enqueue_bash_permission(&mut app, "echo burst");

    let t_burst_1 = t_open + Duration::from_millis(300);
    assert_eq!(app.handle_key_at(key('e'), t_burst_1), None);
    assert_eq!(
        app.permission_guard_expiry(),
        Some(t_burst_1 + PERMISSION_GUARD_WINDOW)
    );

    let t_burst_2 = t_burst_1 + Duration::from_millis(300);
    assert_eq!(app.handle_key_at(key(KeyCode::Backspace), t_burst_2), None);
    assert_eq!(
        app.permission_guard_expiry(),
        Some(t_burst_2 + PERMISSION_GUARD_WINDOW)
    );

    let t_still_guarded = t_burst_2 + Duration::from_millis(200);
    assert_eq!(app.handle_key_at(key('y'), t_still_guarded), None);
    assert!(app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), None);

    let t_unlock = t_burst_2 + PERMISSION_GUARD_WINDOW;
    assert_eq!(app.handle_key_at(key('y'), t_unlock), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_extends_on_continued_editing_keys() {
    let cases = [
        ("Shift+Backspace", shift(KeyCode::Backspace)),
        ("Shift+Delete", shift(KeyCode::Delete)),
        ("Ctrl+W", ctrl('w')),
        ("Alt+Backspace", alt(KeyCode::Backspace)),
        ("Ctrl+Backspace", ctrl(KeyCode::Backspace)),
        ("Ctrl+U", ctrl('u')),
        ("Ctrl+K", ctrl('k')),
        ("Ctrl+J", ctrl('j')),
    ];

    for (name, key_event) in cases {
        let t0 = Instant::now();
        let mut app = test_app();
        app.set_task_clock_override(Some(t0));
        _ = app.handle_key_at(key('h'), t0);

        let t_open = t0 + Duration::from_millis(100);
        app.set_task_clock_override(Some(t_open));
        let mut rx = enqueue_bash_permission(&mut app, "echo edit-burst");

        let t_press = t_open + Duration::from_millis(200);
        assert_eq!(
            app.handle_key_at(key_event, t_press),
            None,
            "case `{name}`: guarded editing key must be absorbed"
        );
        assert!(
            app.has_active_permission_overlay(),
            "case `{name}`: permission overlay must remain open"
        );
        assert_eq!(
            rx.try_recv().ok(),
            None,
            "case `{name}`: guarded editing key must not resolve permission"
        );
        assert_eq!(
            app.permission_guard_expiry(),
            Some(t_press + PERMISSION_GUARD_WINDOW),
            "case `{name}`: continued editing key must extend guard window"
        );
    }
}

#[test]
fn permission_typing_guard_consults_keymap_and_shift_enter_does_not_confirm_modals() {
    let cfg: KeybindingsConfig = toml::from_str(r#""kill-word-left" = "Alt+X""#)
        .expect("parse custom kill-word-left binding");
    let keymap = Keymap::from_config(&cfg).expect("build custom keymap");

    let t0 = Instant::now();
    let mut app = test_app().with_keymap(keymap);
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(50);
    app.set_task_clock_override(Some(t_open));
    let mut rx = enqueue_bash_permission(&mut app, "echo keymap");

    for (step, edit_key) in [
        (100, alt('x')),
        (200, ctrl('w')),
        (300, ctrl('h')),
        (400, alt('d')),
        (500, ctrl('u')),
        (600, ctrl('k')),
        (700, shift(KeyCode::Backspace)),
        (800, shift(KeyCode::Enter)),
    ] {
        let t = t_open + Duration::from_millis(step);
        assert_eq!(app.handle_key_at(edit_key, t), None);
        assert_eq!(
            app.permission_guard_expiry(),
            Some(t + PERMISSION_GUARD_WINDOW),
            "edit key {edit_key:?} must extend active permission guard"
        );
    }

    let t_unlocked = t_open + Duration::from_millis(800) + PERMISSION_GUARD_WINDOW;
    assert_eq!(app.handle_key_at(shift(KeyCode::Enter), t_unlocked), None);
    assert!(
        rx.try_recv().is_err(),
        "Shift+Enter must not confirm unlocked Permission overlay"
    );
    assert_eq!(app.handle_key_at(key(KeyCode::Enter), t_unlocked), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut confirm = Overlay::confirm("Confirm", "Proceed?");
    assert_eq!(confirm.handle_key(shift(KeyCode::Enter)), None);
    assert_eq!(
        confirm.handle_key(key(KeyCode::Enter)),
        Some(OverlayOutcome::Confirmed(true))
    );
}

#[test]
fn permission_typing_guard_applies_to_exit_plan_mode_while_allowing_ctrl_c_and_mouse_click() {
    let t0 = Instant::now();
    let t_open = t0 + Duration::from_millis(100);

    let y_n_only_cases = [
        (
            "ExitPlanMode",
            EXIT_PLAN_MODE_TOOL_NAME,
            json!({ "summary": "Ready to implement" }),
        ),
        ("allow_session=false", "bash", json!({})),
    ];

    for (label, tool_name, args) in y_n_only_cases {
        let mut app = test_app();
        app.set_task_clock_override(Some(t0));
        _ = app.handle_key_at(key('x'), t0);
        app.set_task_clock_override(Some(t_open));
        let mut rx = enqueue_permission(&mut app, tool_name, args);

        if tool_name == EXIT_PLAN_MODE_TOOL_NAME {
            assert!(
                matches!(app.overlay(), Some(Overlay::Confirm { .. })),
                "case `{label}`: expected Confirm overlay"
            );
        } else {
            assert!(
                matches!(
                    app.overlay(),
                    Some(Overlay::Permission {
                        allow_session: false,
                        ..
                    })
                ),
                "case `{label}`: expected Permission overlay with allow_session=false"
            );
        }
        assert!(
            app.is_permission_guard_active(t_open),
            "case `{label}`: expected guard active on open"
        );

        let initial_expiry = Some(t_open + PERMISSION_GUARD_WINDOW);
        for (offset_ms, key_event) in [(50, shift('Y')), (100, shift('N'))] {
            let t = t_open + Duration::from_millis(offset_ms);
            assert_eq!(app.handle_key_at(key_event, t), None);
            assert_eq!(
                app.permission_guard_expiry(),
                initial_expiry,
                "case `{label}`, offset_ms={offset_ms}, key={key_event:?}: decision hotkey must not extend guard"
            );
            assert_eq!(rx.try_recv().ok(), None);
        }

        for (offset_ms, key_event) in [
            (150, key('a')),
            (200, key('d')),
            (250, key(KeyCode::Delete)),
        ] {
            let t = t_open + Duration::from_millis(offset_ms);
            assert_eq!(app.handle_key_at(key_event, t), None);
            assert_eq!(
                app.permission_guard_expiry(),
                Some(t + PERMISSION_GUARD_WINDOW),
                "case `{label}`, offset_ms={offset_ms}, key={key_event:?}: non-decision key must extend guard"
            );
            assert_eq!(rx.try_recv().ok(), None);
        }

        assert_eq!(
            app.handle_key_at(ctrl('c'), t_open + Duration::from_millis(300)),
            None,
            "case `{label}`: Ctrl+C must bypass guard"
        );
        assert!(!app.has_active_permission_overlay());
        assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Deny));
    }

    let mut click_app = test_app();
    click_app.set_task_clock_override(Some(t0));
    _ = click_app.handle_key_at(key('x'), t0);
    click_app.set_task_clock_override(Some(t_open));
    let mut rx = enqueue_bash_permission(&mut click_app, "echo click");
    assert!(click_app.is_permission_guard_active(t_open));

    let mut hit_map = HitMap::default();
    hit_map.push(
        ratatui::layout::Rect::new(0, 0, 20, 3),
        HitTarget::PermissionButton(PermissionChoice::AllowOnce),
    );
    click_app.set_hit_map(hit_map);

    let click_at = t_open + Duration::from_millis(50);
    assert_eq!(left_click_at(&mut click_app, 2, 1, click_at), None);

    assert!(!click_app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_arms_on_mutating_composer_edit_keys() {
    let cases = [
        ("Backspace", key(KeyCode::Backspace)),
        ("Delete", key(KeyCode::Delete)),
        ("non-empty Ctrl+D", ctrl('d')),
        ("Ctrl+W", ctrl('w')),
        ("Shift+Enter", shift(KeyCode::Enter)),
    ];

    for (name, edit_key) in cases {
        let t0 = Instant::now();
        let mut app = test_app();
        app.set_task_clock_override(Some(t0));
        for ch in "hello".chars() {
            _ = app.handle_key_at(key(ch), t0);
        }
        _ = app.handle_key_at(key(KeyCode::Left), t0);

        let t_edit = t0 + PERMISSION_TYPING_RECENCY + Duration::from_millis(50);
        app.set_task_clock_override(Some(t_edit));
        _ = app.handle_key_at(edit_key, t_edit);

        let t_open = t_edit + Duration::from_millis(100);
        app.set_task_clock_override(Some(t_open));
        let _rx = enqueue_bash_permission(&mut app, "echo edit");

        assert!(
            app.is_permission_guard_active(t_open),
            "case `{name}`: mutating composer key must arm permission guard"
        );
    }
}

#[test]
fn permission_typing_guard_ignores_non_mutating_composer_keys() {
    let cases = [
        ("Left", Some("hello"), key(KeyCode::Left)),
        ("Up", Some("line1\nline2"), key(KeyCode::Up)),
        ("empty Ctrl+D", None, ctrl('d')),
    ];

    for (name, seed_text, non_mutating_key) in cases {
        let t0 = Instant::now();
        let mut app = test_app();
        app.set_task_clock_override(Some(t0));
        if let Some(text) = seed_text {
            app.handle_paste_at(text.to_owned(), t0);
        }

        let t_key = t0 + PERMISSION_TYPING_RECENCY + Duration::from_millis(50);
        app.set_task_clock_override(Some(t_key));
        _ = app.handle_key_at(non_mutating_key, t_key);

        let t_open = t_key + Duration::from_millis(100);
        app.set_task_clock_override(Some(t_open));
        let _rx = enqueue_bash_permission(&mut app, "echo noop");

        assert!(
            !app.is_permission_guard_active(t_open),
            "case `{name}`: non-mutating composer key must not arm permission guard"
        );
        assert_eq!(
            app.permission_guard_expiry(),
            None,
            "case `{name}`: non-mutating composer key must leave guard_until unset"
        );
    }
}

#[test]
fn permission_typing_guard_steer_interrupt_and_noop_submits() {
    struct SetupCase {
        name: &'static str,
        setup: fn(&mut App, Instant),
    }

    let t0 = Instant::now();

    let mut busy_app = test_app();
    busy_app.set_task_clock_override(Some(t0));
    busy_app.submit_user_message("running".into(), Vec::new());
    _ = busy_app.handle_key_at(key('x'), t0);

    let t_steer = t0 + Duration::from_millis(20);
    assert!(matches!(
        busy_app.handle_key_at(ctrl(KeyCode::Enter), t_steer),
        Some(AppAction::Steer {
            mode: SteeringMode::Interrupt,
            ..
        })
    ));

    let t_open = t0 + Duration::from_millis(50);
    busy_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut busy_app, "echo after-steer");
    assert!(
        !busy_app.is_permission_guard_active(t_open),
        "submitted SteerInterrupt must clear typing recency"
    );

    let noop_steer_cases = [
        SetupCase {
            name: "idle",
            setup: |app, t| {
                _ = app.handle_key_at(key('x'), t);
            },
        },
        SetupCase {
            name: "manual_compacting",
            setup: |app, t| {
                app.submit_user_message("running".into(), Vec::new());
                app.begin_manual_compaction();
                _ = app.handle_key_at(key('x'), t);
            },
        },
        SetupCase {
            name: "busy_empty",
            setup: |app, t| {
                app.submit_user_message("running".into(), Vec::new());
                _ = app.handle_key_at(key('x'), t);
                _ = app.handle_key_at(key(KeyCode::Backspace), t + Duration::from_millis(10));
            },
        },
    ];

    for case in noop_steer_cases {
        let mut app = test_app();
        app.set_task_clock_override(Some(t0));
        (case.setup)(&mut app, t0);

        assert_eq!(
            app.handle_key_at(ctrl(KeyCode::Enter), t_steer),
            None,
            "case `{}`: no-op SteerInterrupt must return None",
            case.name
        );

        app.set_task_clock_override(Some(t_open));
        let _rx = enqueue_bash_permission(&mut app, "echo after-noop-steer");
        assert!(
            app.is_permission_guard_active(t_open),
            "case `{}`: no-op SteerInterrupt must preserve typing recency",
            case.name
        );
    }

    let mut shell_prefix_app = test_app();
    shell_prefix_app.set_task_clock_override(Some(t0));
    _ = shell_prefix_app.handle_key_at(key('!'), t0);
    assert_eq!(
        shell_prefix_app.handle_key_at(key(KeyCode::Enter), t_steer),
        None
    );

    shell_prefix_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut shell_prefix_app, "echo after-bare-bang");
    assert!(
        shell_prefix_app.is_permission_guard_active(t_open),
        "incomplete `!` shell submit must preserve typing recency"
    );

    let mut side_app = test_app();
    side_app.set_task_clock_override(Some(t0));
    side_app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    _ = side_app.handle_key_at(key('q'), t0);
    assert!(matches!(
        side_app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(10)),
        Some(AppAction::SubmitSideChat { .. })
    ));

    let t_type = t0 + Duration::from_millis(20);
    _ = side_app.handle_key_at(key('a'), t_type);
    assert_eq!(
        side_app.handle_key_at(key(KeyCode::Enter), t_type + Duration::from_millis(10)),
        None
    );

    let t_side_open = t_type + Duration::from_millis(30);
    side_app.set_task_clock_override(Some(t_side_open));
    let _rx = enqueue_bash_permission(&mut side_app, "echo after-streaming-side-enter");
    assert!(
        side_app.is_permission_guard_active(t_side_open),
        "side-chat Enter while streaming must preserve typing recency"
    );
}

#[test]
fn permission_typing_guard_non_empty_shell_submit_clears_recency() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    for ch in "!echo hi".chars() {
        _ = app.handle_key_at(key(ch), t0);
    }

    let t_submit = t0 + Duration::from_millis(20);
    assert!(matches!(
        app.handle_key_at(key(KeyCode::Enter), t_submit),
        Some(AppAction::RunShell { command, .. }) if command == "echo hi"
    ));

    let t_open = t_submit + Duration::from_millis(50);
    app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut app, "echo after-shell");
    assert!(
        !app.is_permission_guard_active(t_open),
        "submitted `!echo hi` shell command must clear typing recency"
    );
}

#[test]
fn permission_typing_guard_covers_subagent_composer_typing_and_submit() {
    let t0 = Instant::now();
    let t_open = t0 + Duration::from_millis(100);

    let make_subagent_app = || {
        let mut app = test_app();
        app.set_task_clock_override(Some(t0));
        app.apply_team_event(spawn_subagent_event(
            "worker",
            "run task",
            TeammateState::Running,
        ));
        assert!(app.focus_subagent("worker"));
        app
    };

    let enqueue_worker_perm = |app: &mut App, cmd: &str| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.enqueue_permission_request(
            PendingPermissionRequest::new(
                "bash",
                serde_json::json!({ "command": cmd }),
                Some("allow bash".into()),
                tx,
            )
            .with_target(crate::app::SessionTarget::Subagent("worker".into())),
        );
        rx
    };

    let mut typed_app = make_subagent_app();
    assert_eq!(typed_app.handle_key_at(key('h'), t0), None);
    typed_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_worker_perm(&mut typed_app, "echo subagent-typed");
    assert!(
        typed_app.is_permission_guard_active(t_open),
        "typing in subagent composer must arm permission guard"
    );

    let mut empty_submit_app = make_subagent_app();
    _ = empty_submit_app.handle_key_at(key('h'), t0);
    _ = empty_submit_app.handle_key_at(key(KeyCode::Backspace), t0 + Duration::from_millis(20));
    assert_eq!(
        empty_submit_app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(40)),
        None
    );
    empty_submit_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_worker_perm(&mut empty_submit_app, "echo subagent-empty-enter");
    assert!(
        empty_submit_app.is_permission_guard_active(t_open),
        "submitting an empty subagent composer must preserve typing recency"
    );

    let mut submitted_app = make_subagent_app();
    _ = submitted_app.handle_key_at(key('h'), t0);
    _ = submitted_app.handle_key_at(key('i'), t0 + Duration::from_millis(10));
    assert_eq!(
        submitted_app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(20)),
        Some(AppAction::SendSubagentMessage {
            to: "worker".into(),
            body: "hi".into(),
        })
    );
    submitted_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_worker_perm(&mut submitted_app, "echo subagent-submitted");
    assert!(
        !submitted_app.is_permission_guard_active(t_open),
        "submitting a non-empty subagent composer message must clear typing recency"
    );
}

#[test]
fn permission_typing_guard_covers_resume_picker_query_and_rename() {
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_millis(50);
    let t_open = t1 + Duration::from_millis(50);

    let open_resume_app = || {
        let (mut app, store) = test_app_with_sessions([
            SessionSeed::new("s-cur").working_dir("/repo/ox"),
            SessionSeed::new("s-other")
                .title("Other")
                .working_dir("/repo/ox"),
        ]);
        app = app.with_cwd("/repo/ox").with_session_id("s-cur");
        app.set_task_clock_override(Some(t0));
        for ch in "/resume".chars() {
            _ = app.handle_key_at(key(ch), t0);
        }
        assert_eq!(app.handle_key_at(key(KeyCode::Enter), t0), None);
        (app, store)
    };

    let (mut query_app, _store) = open_resume_app();
    assert_eq!(query_app.handle_key_at(key('o'), t1), None);
    query_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut query_app, "echo resume-query");
    assert!(
        query_app.is_permission_guard_active(t_open),
        "typing in Resume picker query must arm permission guard"
    );

    let (mut rename_app, _store) = open_resume_app();
    assert_eq!(rename_app.handle_key_at(ctrl('r'), t1), None);
    assert_eq!(
        rename_app.handle_key_at(key('!'), t1 + Duration::from_millis(10)),
        None
    );
    rename_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut rename_app, "echo resume-rename");
    assert!(
        rename_app.is_permission_guard_active(t_open),
        "typing in Resume picker rename draft must arm permission guard"
    );

    let (mut rename_submit_app, store) = open_resume_app();
    assert_eq!(rename_submit_app.handle_key_at(ctrl('r'), t1), None);
    assert_eq!(
        rename_submit_app.handle_key_at(key('!'), t1 + Duration::from_millis(10)),
        None
    );
    assert_eq!(
        rename_submit_app.handle_key_at(key(KeyCode::Enter), t1 + Duration::from_millis(20)),
        None
    );
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .get_session("s-cur")
            .expect("query session")
            .expect("session exists")
            .title,
        "s-cur!"
    );
    rename_submit_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut rename_submit_app, "echo resume-rename-submit");
    assert!(
        !rename_submit_app.is_permission_guard_active(t_open),
        "submitting a non-empty Resume rename must clear typing recency"
    );
}

#[test]
fn permission_typing_guard_handles_paste_across_focus_targets() {
    struct PasteArmCase {
        name: &'static str,
        setup: fn(&mut App, Instant),
    }

    let t0 = Instant::now();
    let t_open = t0 + Duration::from_millis(50);

    let arm_cases = [
        PasteArmCase {
            name: "composer",
            setup: |_, _| {},
        },
        PasteArmCase {
            name: "side_chat",
            setup: |app, _| {
                app.open_side_chat(None, "Side".into(), Vec::new(), 0);
            },
        },
    ];

    for case in arm_cases {
        let mut app = test_app();
        app.set_task_clock_override(Some(t0));
        (case.setup)(&mut app, t0);

        app.handle_paste_at("pasted text".into(), t0);

        app.set_task_clock_override(Some(t_open));
        let _rx = enqueue_bash_permission(&mut app, "echo paste-arm");
        assert!(
            app.is_permission_guard_active(t_open),
            "case `{}`: pasting text must arm permission guard",
            case.name
        );
    }

    let mut guarded_overlay_app = test_app();
    guarded_overlay_app.set_task_clock_override(Some(t0));
    _ = guarded_overlay_app.handle_key_at(key('a'), t0);
    let t_perm = t0 + Duration::from_millis(100);
    guarded_overlay_app.set_task_clock_override(Some(t_perm));
    let _rx = enqueue_bash_permission(&mut guarded_overlay_app, "echo paste-extend");

    let initial_expiry = Some(t_perm + PERMISSION_GUARD_WINDOW);
    guarded_overlay_app.handle_paste_at(String::new(), t_perm + Duration::from_millis(100));
    assert_eq!(
        guarded_overlay_app.permission_guard_expiry(),
        initial_expiry,
        "empty paste must not extend guard"
    );

    let t_paste = t_perm + Duration::from_millis(200);
    guarded_overlay_app.handle_paste_at("burst".into(), t_paste);
    assert_eq!(
        guarded_overlay_app.permission_guard_expiry(),
        Some(t_paste + PERMISSION_GUARD_WINDOW),
        "non-empty paste on guarded overlay must extend guard window"
    );

    let mut unguarded_overlay_app = test_app();
    unguarded_overlay_app.set_task_clock_override(Some(t0));
    let _rx = enqueue_bash_permission(&mut unguarded_overlay_app, "echo paste-unguarded");
    assert_eq!(unguarded_overlay_app.permission_guard_expiry(), None);

    unguarded_overlay_app.handle_paste_at("burst".into(), t0 + Duration::from_millis(50));
    assert_eq!(
        unguarded_overlay_app.permission_guard_expiry(),
        None,
        "paste on unguarded overlay must not arm a new guard"
    );
    assert!(!unguarded_overlay_app.is_permission_guard_active(t0 + Duration::from_millis(50)));
}

#[test]
fn permission_typing_guard_paste_after_expiry_clears_without_extending() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('a'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut app, "echo paste-expired");
    assert_eq!(
        app.permission_guard_expiry(),
        Some(t_open + PERMISSION_GUARD_WINDOW)
    );

    let t_after_expiry = t_open + PERMISSION_GUARD_WINDOW + Duration::from_millis(10);
    app.handle_paste_at("late".into(), t_after_expiry);
    assert_eq!(app.permission_guard_expiry(), None);
    assert!(!app.is_permission_guard_active(t_after_expiry));
}

#[test]
fn permission_typing_guard_arms_on_trigger_completion_and_clears_on_slash_enter() {
    let (_temp, skills) = review_skill_registry();
    let t0 = Instant::now();
    let t_stale = t0 + PERMISSION_TYPING_RECENCY + Duration::from_millis(50);

    let mut tab_app = test_app().with_skills(&skills);
    tab_app.set_task_clock_override(Some(t0));
    for ch in "/he".chars() {
        _ = tab_app.handle_key_at(key(ch), t0);
    }
    assert!(tab_app.active_trigger().is_some());

    tab_app.set_task_clock_override(Some(t_stale));
    assert_eq!(tab_app.handle_key_at(key(KeyCode::Tab), t_stale), None);
    assert_eq!(tab_app.input(), "/help ");

    let t_open = t_stale + Duration::from_millis(50);
    tab_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut tab_app, "echo after-tab");
    assert!(
        tab_app.is_permission_guard_active(t_open),
        "Tab trigger acceptance must arm permission guard"
    );

    let mut arg_enter_app = test_app().with_skills(&skills);
    arg_enter_app.set_task_clock_override(Some(t0));
    for ch in "please $rev".chars() {
        _ = arg_enter_app.handle_key_at(key(ch), t0);
    }
    assert!(arg_enter_app.active_trigger().is_some());

    arg_enter_app.set_task_clock_override(Some(t_stale));
    assert_eq!(
        arg_enter_app.handle_key_at(key(KeyCode::Enter), t_stale),
        None
    );
    assert_eq!(arg_enter_app.input(), "please $review ");

    arg_enter_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut arg_enter_app, "echo after-skill-enter");
    assert!(
        arg_enter_app.is_permission_guard_active(t_open),
        "non-command trigger Enter acceptance must arm permission guard"
    );

    let mut slash_enter_app = test_app().with_skills(&skills);
    slash_enter_app.set_task_clock_override(Some(t0));
    for ch in "/he".chars() {
        _ = slash_enter_app.handle_key_at(key(ch), t0);
    }
    assert!(slash_enter_app.active_trigger().is_some());

    let t_submit = t0 + Duration::from_millis(50);
    assert_eq!(
        slash_enter_app.handle_key_at(key(KeyCode::Enter), t_submit),
        None
    );
    assert!(matches!(
        slash_enter_app.overlay(),
        Some(Overlay::Help { .. })
    ));
    assert_eq!(
        slash_enter_app.handle_key_at(key(KeyCode::Esc), t_submit),
        None
    );

    let t_after_submit = t_submit + Duration::from_millis(50);
    slash_enter_app.set_task_clock_override(Some(t_after_submit));
    let _rx = enqueue_bash_permission(&mut slash_enter_app, "echo after-slash-enter");
    assert!(
        !slash_enter_app.is_permission_guard_active(t_after_submit),
        "line-start slash command Enter must fall through to submit and clear typing"
    );
}

#[test]
fn permission_typing_guard_promotes_queued_permission_after_non_permission_overlay_closes() {
    let t0 = Instant::now();

    let mut recent_app = test_app();
    recent_app.set_task_clock_override(Some(t0));
    _ = recent_app.handle_key_at(key('a'), t0);
    recent_app.open_overlay(Overlay::info("Info", "Details", false));
    let _rx = enqueue_bash_permission(&mut recent_app, "echo queued-recent");
    assert!(!recent_app.has_active_permission_overlay());

    let t_close_recent = t0 + Duration::from_millis(200);
    assert_eq!(
        recent_app.handle_key_at(key(KeyCode::Esc), t_close_recent),
        None
    );

    assert!(recent_app.has_active_permission_overlay());
    assert!(recent_app.is_permission_guard_active(t_close_recent));
    assert_eq!(
        recent_app.permission_guard_expiry(),
        Some(t_close_recent + PERMISSION_GUARD_WINDOW)
    );

    let mut stale_app = test_app();
    stale_app.set_task_clock_override(Some(t0));
    _ = stale_app.handle_key_at(key('a'), t0);
    stale_app.open_overlay(Overlay::info("Info", "Details", false));
    let mut stale_rx = enqueue_bash_permission(&mut stale_app, "echo queued-stale");
    assert!(!stale_app.has_active_permission_overlay());

    let t_close_stale = t0 + PERMISSION_TYPING_RECENCY;
    assert_eq!(
        stale_app.handle_key_at(key(KeyCode::Esc), t_close_stale),
        None
    );

    assert!(stale_app.has_active_permission_overlay());
    assert!(!stale_app.is_permission_guard_active(t_close_stale));
    assert_eq!(stale_app.permission_guard_expiry(), None);
    assert_eq!(stale_app.handle_key_at(key('y'), t_close_stale), None);
    assert_eq!(stale_rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut cleared_app = test_app();
    cleared_app.set_task_clock_override(Some(t0));
    cleared_app
        .commands_mut()
        .register("pick", "Pick an option", |_| {
            CommandEffect::Local(LocalEffect::OpenOverlay(Overlay::select(
                "Options",
                vec!["one".into()],
            )))
        });
    for ch in "/pick".chars() {
        _ = cleared_app.handle_key_at(key(ch), t0);
    }
    assert_eq!(
        cleared_app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(20)),
        None
    );
    let mut cleared_rx = enqueue_bash_permission(&mut cleared_app, "echo queued-cleared");
    assert!(!cleared_app.has_active_permission_overlay());

    let t_close_cleared = t0 + Duration::from_millis(100);
    assert_eq!(
        cleared_app.handle_key_at(key(KeyCode::Esc), t_close_cleared),
        None
    );

    assert!(cleared_app.has_active_permission_overlay());
    assert!(!cleared_app.is_permission_guard_active(t_close_cleared));
    assert_eq!(cleared_app.handle_key_at(key('y'), t_close_cleared), None);
    assert_eq!(cleared_rx.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_does_not_leak_to_queued_followup_permission() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let mut rx1 = enqueue_bash_permission(&mut app, "echo first");
    let mut rx2 = enqueue_bash_permission(&mut app, "echo second");
    assert!(app.is_permission_guard_active(t_open));

    let t_resolve = t_open + Duration::from_millis(100);
    assert!(t_resolve < t0 + PERMISSION_TYPING_RECENCY);
    assert_eq!(app.handle_key_at(ctrl('c'), t_resolve), None);
    assert_eq!(rx1.try_recv().ok(), Some(PermissionDecision::Deny));

    assert!(app.has_active_permission_overlay());
    assert!(!app.is_permission_guard_active(t_resolve));
    assert_eq!(app.handle_key_at(key('y'), t_resolve), None);
    assert_eq!(rx2.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_protects_side_chat_typing_and_clears_on_side_submit() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    app.open_side_chat(None, "Side".into(), Vec::new(), 0);

    _ = app.handle_key_at(key('s'), t0);
    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let mut rx = enqueue_bash_permission(&mut app, "echo side");

    assert!(app.is_permission_guard_active(t_open));
    assert_eq!(
        app.handle_key_at(key('y'), t_open + Duration::from_millis(100)),
        None
    );
    assert_eq!(rx.try_recv().ok(), None);
    assert_eq!(
        app.handle_key_at(key('y'), t_open + PERMISSION_GUARD_WINDOW),
        None
    );
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let t_side = t_open + PERMISSION_GUARD_WINDOW + Duration::from_millis(50);
    app.set_task_clock_override(Some(t_side));
    _ = app.handle_key_at(key('q'), t_side);
    assert!(matches!(
        app.handle_key_at(key(KeyCode::Enter), t_side + Duration::from_millis(20)),
        Some(AppAction::SubmitSideChat { .. })
    ));

    let t_after_submit = t_side + Duration::from_millis(40);
    app.set_task_clock_override(Some(t_after_submit));
    let mut rx2 = enqueue_bash_permission(&mut app, "echo after-side-submit");

    assert!(!app.is_permission_guard_active(t_after_submit));
    assert_eq!(app.handle_key_at(key('y'), t_after_submit), None);
    assert_eq!(rx2.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_side_chat_mutating_and_non_mutating_keys() {
    let t0 = Instant::now();
    let mut mutating_app = test_app();
    mutating_app.set_task_clock_override(Some(t0));
    mutating_app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    _ = mutating_app.handle_key_at(key('a'), t0);

    let t_edit = t0 + PERMISSION_TYPING_RECENCY + Duration::from_millis(50);
    mutating_app.set_task_clock_override(Some(t_edit));
    _ = mutating_app.handle_key_at(key(KeyCode::Backspace), t_edit);

    let t_open = t_edit + Duration::from_millis(100);
    mutating_app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut mutating_app, "echo side-mut");
    assert!(
        mutating_app.is_permission_guard_active(t_open),
        "mutating key in Side Chat must arm permission guard"
    );

    let mut non_mutating_app = test_app();
    non_mutating_app.set_task_clock_override(Some(t0));
    non_mutating_app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    non_mutating_app.handle_paste_at("hello".into(), t0);

    non_mutating_app.set_task_clock_override(Some(t_edit));
    _ = non_mutating_app.handle_key_at(key(KeyCode::Left), t_edit);

    non_mutating_app.set_task_clock_override(Some(t_open));
    let _rx2 = enqueue_bash_permission(&mut non_mutating_app, "echo side-noop");
    assert!(
        !non_mutating_app.is_permission_guard_active(t_open),
        "non-mutating navigation key in Side Chat must not arm permission guard"
    );
}

#[test]
fn permission_guard_expire_transitions_once_at_deadline() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let _rx = enqueue_bash_permission(&mut app, "cargo test");
    let expected_expiry = t_open + PERMISSION_GUARD_WINDOW;

    let before_expiry = t_open + Duration::from_millis(100);
    assert!(!app.expire_permission_guard(before_expiry));
    assert_eq!(app.permission_guard_expiry(), Some(expected_expiry));

    assert!(app.expire_permission_guard(expected_expiry));
    assert_eq!(app.permission_guard_expiry(), None);

    assert!(!app.expire_permission_guard(expected_expiry + Duration::from_millis(10)));
    assert_eq!(app.permission_guard_expiry(), None);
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
        Some(&OverlayOutcome::InspectorAction(
            InspectorActionKind::ReloadPlugin("broken".into())
        ))
    );

    assert_eq!(app.handle_key(key('R')), Some(AppAction::ReloadPlugins));
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
    assert_eq!(
        app.last_overlay_outcome(),
        Some(&OverlayOutcome::InspectorAction(
            InspectorActionKind::ReloadAllPlugins
        ))
    );

    assert_eq!(app.handle_key(key('q')), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));

    app.open_plugin_status_overlay();
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
    app.submit_user_message("busy".into(), Vec::new());
    let entry_count = app.entries().len();
    assert_eq!(app.handle_key(key('R')), None);
    assert_eq!(app.entries().len(), entry_count);
    let notice = app
        .notices()
        .get("command.busy")
        .expect("busy inspector reload should emit a notice");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert_eq!(
        notice.message,
        "Cannot reload plugins while the agent is busy."
    );
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
}

#[test]
fn theme_picker_live_previews_reverts_on_esc_and_applies_session_only_on_enter() {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(
        dir.path().join("ocean.toml"),
        indoc! {r##"
            inherits = "catppuccin-mocha"

            [message.user_prefix]
            fg = "#00aaff"

            [tui.input]
            border = "rounded"
        "##},
    )
    .expect("write custom theme");

    let mut app = test_app()
        .with_themes_dir(Some(dir.path().to_path_buf()))
        .with_tui_layers(None, toml::Table::new());
    let initial_theme = app.theme().clone();
    let initial_border = app.tui_config().input.border;
    assert_eq!(app.active_theme_name(), "catppuccin-mocha");

    type_text(&mut app, "/theme");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(Overlay::Select { title, list, .. }) = app.overlay() else {
        panic!("expected theme select overlay");
    };
    assert_eq!(title, "Theme");
    assert_eq!(list.items[0], "catppuccin-mocha (active)");
    assert!(list.items.iter().any(|item| item == "ocean (custom)"));

    // Navigate down to catppuccin-latte -> live preview updates immediately.
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.theme(), &Theme::by_name("catppuccin-latte").unwrap());
    assert_eq!(
        app.active_theme_name(),
        "catppuccin-mocha",
        "preview must not overwrite committed active_theme_name"
    );

    // Esc reverts back to the previous theme without queueing a notice.
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.theme(), &initial_theme);
    assert_eq!(app.active_theme_name(), "catppuccin-mocha");
    assert!(app.notices().primary().is_none());

    // Reopen, filter to custom `ocean` theme -> live previews color and `[tui]` override.
    type_text(&mut app, "/theme");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut app, "ocean");
    assert_eq!(app.tui_config().input.border, InputBorderStyle::Rounded);
    assert_eq!(
        app.theme().message.user_prefix.fg,
        Some(ratatui::style::Color::Rgb(0x00, 0xaa, 0xff))
    );

    // Enter commits session-only selection and displays persistence hint in NoticeBar.
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.active_theme_name(), "ocean");
    assert_eq!(app.tui_config().input.border, InputBorderStyle::Rounded);
    let notice = app.notices().primary().expect("persistence hint notice");
    assert_eq!(notice.severity, NoticeSeverity::Info);
    assert!(notice.message.contains("ocean"), "{}", notice.message);
    assert!(
        notice.message.contains("session only")
            && notice.message.contains("theme = \"ocean\"")
            && notice.message.contains("config.toml"),
        "{}",
        notice.message
    );

    // Switching back to a built-in theme clears the custom theme's `[tui]` override.
    type_text(&mut app, "/theme ansi");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.active_theme_name(), "ansi");
    assert_eq!(app.theme(), &Theme::by_name("ansi").unwrap());
    assert_eq!(app.tui_config().input.border, initial_border);

    // Unknown theme name warns and leaves active theme untouched.
    type_text(&mut app, "/theme nonexistent");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.active_theme_name(), "ansi");
    assert_eq!(app.theme(), &Theme::by_name("ansi").unwrap());
    let warn = app
        .notices()
        .iter()
        .find(|n| n.severity == NoticeSeverity::Warn)
        .expect("warning notice for unknown theme");
    assert!(warn.message.contains("unknown theme `nonexistent`"));
}

#[test]
fn theme_picker_previews_on_mouse_scroll_and_reverts_on_ctrl_c_outside_click_or_replace() {
    let mut app = test_app();
    let initial_theme = app.theme().clone();
    let latte = Theme::by_name("catppuccin-latte").expect("catppuccin-latte");

    // Mouse scroll previews live and Ctrl+C reverts.
    type_text(&mut app, "/theme");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert_eq!(app.theme(), &latte);
    assert_eq!(app.handle_key(ctrl('c')), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.theme(), &initial_theme);

    // Outside click dismisses and reverts.
    type_text(&mut app, "/theme");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.theme(), &latte);
    let now = app.task_clock_now();
    assert_eq!(left_click_at(&mut app, 0, 0, now), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.theme(), &initial_theme);

    // Replacing an active ThemePicker with another overlay reverts the live preview.
    type_text(&mut app, "/theme");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.theme(), &latte);
    app.open_overlay(Overlay::info("Notice", "replaced", false));
    assert_eq!(app.theme(), &initial_theme);
}

#[test]
fn theme_picker_surfaces_tui_override_errors_and_round_trip_custom_paths() {
    let dir = TempDir::new().expect("tempdir");
    let shadow_path = dir.path().join("ansi.toml");
    std::fs::write(
        &shadow_path,
        indoc! {r##"
            inherits = "catppuccin-mocha"

            [message.user_prefix]
            fg = "#44cc88"

            [tui.input]
            border = "rounded"
        "##},
    )
    .expect("write shadowed custom theme");
    let solar_path = dir.path().join("solar.toml");
    std::fs::write(
        &solar_path,
        indoc! {r##"
            inherits = "catppuccin-mocha"

            [message.user_prefix]
            fg = "#ffaa00"
        "##},
    )
    .expect("write solar theme");

    // A user `[tui]` override with an unknown key triggers a `resolve_tui_config` error when
    // re-resolving on theme switch, while the palette still applies and surfaces a warning notice.
    let invalid_user_tui: toml::Table = toml::from_str("unknown_section = 1").expect("parse table");
    let mut app = test_app()
        .with_themes_dir(Some(dir.path().to_path_buf()))
        .with_themes_dir_config_local(false)
        .with_tui_layers(None, invalid_user_tui);

    type_text(&mut app, "/theme solar");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.theme().message.user_prefix.fg,
        Some(ratatui::style::Color::Rgb(0xff, 0xaa, 0x00))
    );
    let notice = app.notices().primary().expect("warning notice");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert!(
        notice.message.contains("[tui] overrides skipped"),
        "{}",
        notice.message
    );
    assert!(
        notice.message.contains(&solar_path.display().to_string()),
        "fallback custom theme must emit full path in persistence hint: {}",
        notice.message
    );

    // Selecting a custom theme whose stem shadows a built-in emits its file path even when local.
    let mut local_app = test_app()
        .with_themes_dir(Some(dir.path().to_path_buf()))
        .with_themes_dir_config_local(true);
    type_text(&mut local_app, "/theme");
    assert_eq!(local_app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut local_app, "ansi (custom)");
    assert_eq!(local_app.handle_key(key(KeyCode::Enter)), None);
    let notice = local_app.notices().primary().expect("shadow notice");
    assert_eq!(notice.severity, NoticeSeverity::Info);
    assert!(
        notice.message.contains(&shadow_path.display().to_string()),
        "shadowed custom theme must emit full path in persistence hint: {}",
        notice.message
    );
}

#[test]
fn theme_picker_reverts_when_selected_custom_theme_is_invalid() {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(dir.path().join("broken.toml"), "not = [valid toml").expect("write broken");

    let mut app = test_app()
        .with_themes_dir(Some(dir.path().to_path_buf()))
        .with_tui_config(TuiConfig::default());
    let initial_theme = app.theme().clone();

    type_text(&mut app, "/theme");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    type_text(&mut app, "broken");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.theme(), &initial_theme);
    assert_eq!(app.active_theme_name(), "catppuccin-mocha");
    assert!(
        app.notices()
            .iter()
            .any(|n| n.severity == NoticeSeverity::Warn && n.message.contains("failed to load"))
    );
}

fn sample_doctor_report() -> DoctorReport {
    DoctorReport {
        checks: vec![
            DoctorCheck {
                name: "environment".into(),
                status: DoctorCheckStatus::Pass,
                summary: "ox 0.2.0".into(),
                details: vec!["cwd: /workspace".into()],
            },
            DoctorCheck {
                name: "config".into(),
                status: DoctorCheckStatus::Warn,
                summary: "no config file found".into(),
                details: vec!["searched: ~/.config/ox/config.toml".into()],
            },
            DoctorCheck {
                name: "plugins".into(),
                status: DoctorCheckStatus::Fail,
                summary: "1 plugin failed".into(),
                details: vec!["ox-plugin-mcp: spawn failed".into()],
            },
        ],
    }
}

#[test]
fn doctor_overlay_renders_report_expands_details_and_copies() {
    let mut app = test_app();

    type_text(&mut app, "/doctor extra");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "Usage: /doctor"
    ));

    type_text(&mut app, "/doctor");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunDoctor { generation: 1 })
    );
    let Some(Overlay::Inspector(state)) = app.overlay() else {
        panic!("expected doctor inspector overlay");
    };
    assert_eq!(state.title, "Doctor");
    assert_eq!(
        state.banner,
        Some((InspectorStatus::Pending, "Running diagnostics...".into()))
    );
    assert!(app.needs_spinner());

    app.apply_doctor_result(1, Ok(sample_doctor_report()));
    let Some(Overlay::Inspector(state)) = app.overlay() else {
        panic!("expected doctor inspector overlay");
    };
    assert_eq!(
        state.banner,
        Some((
            InspectorStatus::Error,
            "1 passed, 1 warning, 1 failed".into()
        ))
    );
    assert_eq!(state.items.len(), 3);
    assert_eq!(state.selected_id.as_deref(), Some("doctor:config"));

    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let backend = ratatui::backend::TestBackend::new(90, 24);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("render doctor overlay");
    let screen = buffer_text(terminal.backend().buffer());
    assert!(screen.contains("Doctor"), "{screen}");
    assert!(screen.contains("1 passed, 1 warning, 1 failed"), "{screen}");
    assert!(
        screen.contains("searched: ~/.config/ox/config.toml"),
        "{screen}"
    );
    assert!(screen.contains("rerun"), "{screen}");

    assert_eq!(
        app.handle_key(key('c')),
        Some(AppAction::CopyToClipboard(
            "config: no config file found\nsearched: ~/.config/ox/config.toml".into()
        ))
    );
    assert_eq!(app.handle_key(key('q')), None);
    assert!(app.overlay().is_none());
}

#[test]
fn doctor_overlay_reruns_in_place_ignores_stale_results_and_surfaces_errors() {
    let mut app = test_app();
    type_text(&mut app, "/doctor");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunDoctor { generation: 1 })
    );
    assert_eq!(app.handle_key(key('R')), None);

    app.apply_doctor_result(1, Ok(sample_doctor_report()));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);

    assert_eq!(
        app.handle_key(key('R')),
        Some(AppAction::RunDoctor { generation: 2 })
    );
    app.apply_doctor_result(1, Err("stale error".into()));
    let Some(Overlay::Inspector(state)) = app.overlay() else {
        panic!("expected doctor inspector overlay");
    };
    assert_eq!(
        state.banner,
        Some((InspectorStatus::Pending, "Running diagnostics...".into()))
    );
    assert!(state.is_expanded("doctor:config"));

    app.apply_doctor_result(2, Err("disk unreadable".into()));
    let Some(Overlay::Inspector(state)) = app.overlay() else {
        panic!("expected doctor inspector overlay");
    };
    assert_eq!(
        state.banner,
        Some((
            InspectorStatus::Error,
            "Doctor diagnostics failed: disk unreadable".into()
        ))
    );
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
}

#[test]
fn doctor_overlay_renders_unavailable_banner_verbatim() {
    let mut app = test_app();
    type_text(&mut app, "/doctor");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunDoctor { generation: 1 })
    );

    app.apply_doctor_unavailable(99);
    let Some(Overlay::Inspector(state)) = app.overlay() else {
        panic!("expected doctor inspector overlay");
    };
    assert_eq!(
        state.banner,
        Some((InspectorStatus::Pending, "Running diagnostics...".into()))
    );

    app.apply_doctor_unavailable(1);
    let Some(Overlay::Inspector(state)) = app.overlay() else {
        panic!("expected doctor inspector overlay");
    };
    assert_eq!(
        state.banner,
        Some((
            InspectorStatus::Error,
            "Doctor diagnostics are unavailable in this session.".into()
        ))
    );
}

#[test]
fn context_overlay_refreshes_live_on_turn_usage() {
    let mut app = test_app().with_context_window(100_000);
    for ch in "/context".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));

    let Some(Overlay::Info { title, body, .. }) = app.overlay() else {
        panic!("expected context breakdown info overlay");
    };
    assert_eq!(title, "Context Breakdown");
    assert!(
        body.contains("0 / 100.0K (0.0%, estimated)"),
        "initial body: {body}"
    );

    app.apply_agent_event(ox_core::agent::AgentEvent::TurnUsage(
        ox_core::client::Usage {
            input_tokens: 25_000,
            output_tokens: 5_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        },
    ));

    let Some(Overlay::Info { body, .. }) = app.overlay() else {
        panic!("expected context breakdown info overlay to stay open");
    };
    assert!(
        body.contains("30.0K / 100.0K (30.0%)"),
        "expected live-refreshed context body, got: {body}"
    );
}

#[test]
fn help_overlay_filters_deterministically_and_dispatches_actions() {
    let temp = TempDir::new().expect("create tempdir");
    write_test_skill(
        temp.path(),
        "review",
        indoc! {"
            ---
            name: review
            description: Review code changes
            user-invocable: true
            ---
            Review carefully.
        "},
    );
    write_test_skill(
        temp.path(),
        "rust-rules",
        indoc! {"
            ---
            name: rust-rules
            description: Rust editing conventions
            activation: always
            user-invocable: false
            on-files:
              - \"**/*.rs\"
            on-tools:
              - edit
            on-match: any
            ---
            Follow Rust rules.
        "},
    );
    let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
    let mut app = test_app().with_skills(&skills);

    // `/help skill` opens pre-populated and ranks Skill entries ahead of description mentions.
    type_text(&mut app, "/help skill");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(overlay) = app.overlay() else {
        panic!("expected help overlay");
    };
    let filtered = overlay.filtered_help_entries();
    assert!(filtered.len() >= 2);
    assert_eq!(filtered[0].source, HelpSource::Skill);
    assert!(
        filtered
            .iter()
            .any(|e| e.name == "/review" && e.action.is_some())
    );
    let rust_rules = filtered
        .iter()
        .find(|e| e.name == "rust-rules")
        .expect("non-user-invocable skill entry");
    assert!(rust_rules.action.is_none());
    assert_eq!(
        rust_rules.meta,
        vec![
            "Activation: always (model-invocable only)",
            "On files: **/*.rs",
            "On tools: edit",
            "Match mode: any",
        ]
    );

    // Mouse wheel moves selection and clicking a non-actionable skill row keeps the overlay open.
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Help { list, .. }) if list.selected == 1
    ));
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 24)).expect("terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("draw help overlay");
    let now = Instant::now();
    let (rust_col, rust_row) =
        crate::test_support::find_text(terminal.backend().buffer(), "rust-rules");
    assert_eq!(left_click_at(&mut app, rust_col, rust_row, now), None);
    assert!(matches!(app.overlay(), Some(Overlay::Help { .. })));

    // Clicking an actionable skill row prefills `/<skill> `.
    let (review_col, review_row) =
        crate::test_support::find_text(terminal.backend().buffer(), "/review");
    assert_eq!(left_click_at(&mut app, review_col, review_row, now), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "/review ");

    // Selecting an immediate no-arg command (`/palette`) runs it directly.
    app.open_help_overlay(Some("palette"));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Palette { .. })));
    app.handle_key(key(KeyCode::Esc));

    // Selecting a queued no-arg command (`/clear`) prefills without executing immediately.
    app.open_help_overlay(Some("clear"));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "/clear");

    // Selecting `/help` itself or a keybinding is a no-op and keeps the overlay open.
    app.open_help_overlay(Some("/help"));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Help { .. })));
    app.open_help_overlay(Some("open-editor"));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Help { .. })));
}

#[test]
fn palette_prefills_required_arg_commands_and_read_only_overlays_copy_with_y() {
    let mut app = test_app();
    app.open_palette();
    type_text(&mut app, "/btw");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "/btw ");

    app.open_overlay(Overlay::info("Details", "copyable body", false));
    assert_eq!(
        app.handle_key(key('y')),
        Some(AppAction::CopyToClipboard("copyable body".into()))
    );

    let mut insp_app = test_app();
    insp_app.mark_plugin_unavailable("alpha");
    insp_app.open_plugin_status_overlay();
    let copied = insp_app.handle_key(key('y'));
    assert!(
        matches!(copied, Some(AppAction::CopyToClipboard(ref text)) if text.contains("alpha")),
        "pressing y in inspector must copy selected item, got: {copied:?}"
    );
}

#[test]
fn format_permission_arguments_filters_orders_and_truncates() {
    assert_eq!(format_permission_arguments(&serde_json::Value::Null), None);
    assert_eq!(format_permission_arguments(&serde_json::json!({})), None);
    assert_eq!(
        format_permission_arguments(&serde_json::json!({
            "empty_str": "   ",
            "empty_arr": [],
            "empty_obj": {},
            "null_val": null
        })),
        None
    );

    let ordered = format_permission_arguments(&serde_json::json!({
        "zeta": true,
        "alpha": 42,
        "command": "cargo test",
        "path": "/repo/src",
        "nested": ["a", "b"],
        "ignored": ""
    }))
    .expect("formatted arguments");
    assert_eq!(
        ordered,
        indoc! {r#"
            command: cargo test
            path: /repo/src
            alpha: 42
            nested: ["a","b"]
            zeta: true"#}
    );

    let long_utf8 = "测".repeat(250);
    let truncated_chars = format_permission_arguments(&serde_json::json!({
        "command": long_utf8
    }))
    .expect("truncated chars");
    assert!(truncated_chars.starts_with("command: "));
    assert!(truncated_chars.ends_with("..."));
    assert_eq!(
        truncated_chars
            .strip_prefix("command: ")
            .unwrap()
            .strip_suffix("...")
            .unwrap()
            .chars()
            .count(),
        240
    );

    let many_lines = "l1\nl2\nl3\nl4\nl5\nl6";
    let truncated_lines = format_permission_arguments(&serde_json::json!({
        "query": many_lines
    }))
    .expect("truncated lines");
    assert_eq!(truncated_lines, "query: l1\nl2\nl3\nl4...");

    assert_eq!(
        format_permission_arguments(&serde_json::json!(["raw", 1])),
        Some(r#"["raw",1]"#.to_owned())
    );
}

fn review_skill_registry() -> (TempDir, Arc<SkillRegistry>) {
    let temp = TempDir::new().expect("create tempdir");
    write_test_skill(
        temp.path(),
        "review",
        indoc! {"
            ---
            name: review
            description: Review changes
            ---

            Check edge cases carefully.
        "},
    );
    let skills = Arc::new(SkillRegistry::discover(&[temp.path().to_path_buf()]));
    (temp, skills)
}

fn left_click_at(app: &mut App, column: u16, row: u16, now: Instant) -> Option<AppAction> {
    assert_eq!(
        app.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
            now,
        ),
        None
    );
    app.handle_mouse_at(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        },
        now,
    )
}
