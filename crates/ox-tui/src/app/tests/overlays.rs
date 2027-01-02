use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, PermissionHandler, SteeringMode};
use ox_core::client::StopReason;
use ox_core::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport};
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use ox_core::message::Message;
use ox_core::permissions::{
    PermissionGateContext, PermissionRequest, SessionMode, evaluate_tool_permission,
};
use ox_core::subagent::TeammateState;
use ox_core::test_support::SessionSeed;
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use ox_protocol::plugin::{HostSelectItem, HostSelectParams, HostSelectResult};
use serde_json::json;
use tempfile::TempDir;

use super::super::overlay::format_permission_arguments;
use super::super::{
    App, AppAction, FocusTarget, NormalFocus, OverlayKind, PERMISSION_GUARD_WINDOW,
    PERMISSION_TYPING_RECENCY, TranscriptEntry,
};
use super::{alt, ctrl, key, shift, test_app, test_app_with_sessions, type_text};
use crate::input::command::{CommandEffect, DaemonCommandSpec, LocalEffect, PluginCommandTarget};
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
            ["alpha", "beta"],
        )))
    });
    type_text(&mut app, "/pick");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.overlay().is_some());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.last_overlay_outcome(), Some(&OverlayOutcome::Dismissed));

    app.open_overlay(Overlay::select("Pick", ["one", "two"]));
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
    assert!(matches!(app.overlay(), Some(Overlay::Select { .. })));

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
    assert!(matches!(app.overlay(), Some(Overlay::Select { .. })));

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
    let Some(Overlay::Select { list, .. }) = app.overlay() else {
        panic!("expected palette overlay");
    };
    let entry = list
        .items
        .iter()
        .find(|entry| entry.label == CommandId::ToggleExpand.name())
        .expect("toggle_expand palette entry");
    assert_eq!(entry.shortcut, None);
}

#[test]
fn completion_popup_navigates_inserts_and_submits_inline_skill_token() {
    let mut app = app_with_review_skill();

    type_text(&mut app, "please $rev");
    assert!(app.active_trigger().is_some());
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "please $review ");
    assert!(app.active_trigger().is_none());

    type_text(&mut app, "$HOME");
    let Some(AppAction::Submit {
        content,
        context_tags,
        ..
    }) = app.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected submit action");
    };
    assert_eq!(context_tags, Vec::<String>::new());
    assert_eq!(
        content,
        vec![ox_core::message::ContentBlock::Text {
            text: "please $review $HOME".to_owned(),
            citations: Vec::new(),
        }]
    );
}

#[test]
fn completion_popup_completes_inline_skill_after_cjk_text() {
    let mut app = app_with_review_skill();

    type_text(&mut app, "用$rev");
    let trigger = app.active_trigger().expect("cjk inline skill trigger");
    assert_eq!(trigger.prefix, '$');
    assert_eq!(trigger.start_byte, "用".len());
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert_eq!(app.input(), "用$review ");
    assert!(app.active_trigger().is_none());

    type_text(&mut app, "检查");
    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected submit action");
    };
    assert_eq!(
        content,
        vec![ox_core::message::ContentBlock::Text {
            text: "用$review 检查".to_owned(),
            citations: Vec::new(),
        }]
    );

    let mut mid_app = app_with_review_skill();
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

    let mut exact_app = app_with_review_skill();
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
    assert_eq!(
        content,
        vec![ox_core::message::ContentBlock::Text {
            text: "用$review".to_owned(),
            citations: Vec::new(),
        }]
    );

    let mut direct_app = app_with_review_skill();
    type_text(&mut direct_app, "用$review检查");
    let Some(AppAction::Submit { content, .. }) = direct_app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected direct submit action");
    };
    assert_eq!(
        content,
        vec![ox_core::message::ContentBlock::Text {
            text: "用$review检查".to_owned(),
            citations: Vec::new(),
        }]
    );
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
fn permission_typing_guard_arming_and_clearing_rules() {
    // Idle, submitted, and stale typing do not arm the guard.
    let mut idle = GuardHarness::new();
    let mut rx = idle.open_bash_perm("echo hi");
    assert!(!idle.is_guarded());
    assert_eq!(idle.key(key('y')), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut submitted = GuardHarness::new();
    _ = submitted.key(key('h'));
    submitted.advance_ms(50);
    _ = submitted.key(key(KeyCode::Enter));
    submitted.advance_ms(50);
    let mut rx = submitted.open_bash_perm("echo hi");
    assert!(!submitted.is_guarded());
    assert_eq!(submitted.key(key('y')), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut stale = GuardHarness::new();
    _ = stale.key(key('h'));
    stale.advance(PERMISSION_TYPING_RECENCY);
    let mut rx = stale.open_bash_perm("echo hi");
    assert!(!stale.is_guarded());
    assert_eq!(stale.key(key('n')), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Deny));

    // Mutating edit keys arm the guard, while navigation keys and empty Ctrl+D do not.
    for (name, edit_key) in [
        ("Backspace", key(KeyCode::Backspace)),
        ("Delete", key(KeyCode::Delete)),
        ("non-empty Ctrl+D", ctrl('d')),
        ("Ctrl+W", ctrl('w')),
        ("Shift+Enter", shift(KeyCode::Enter)),
    ] {
        let mut h = GuardHarness::new();
        h.type_str("hello");
        _ = h.key(key(KeyCode::Left));
        h.advance(PERMISSION_TYPING_RECENCY + Duration::from_millis(50));
        _ = h.key(edit_key);
        h.advance_ms(100);
        let _rx = h.open_bash_perm("echo edit");
        assert!(h.is_guarded(), "case `{name}` must arm permission guard");
    }

    for (name, seed, non_mutating_key) in [
        ("Left", Some("hello"), key(KeyCode::Left)),
        ("Up", Some("line1\nline2"), key(KeyCode::Up)),
        ("empty Ctrl+D", None, ctrl('d')),
    ] {
        let mut h = GuardHarness::new();
        if let Some(text) = seed {
            h.paste(text);
        }
        h.advance(PERMISSION_TYPING_RECENCY + Duration::from_millis(50));
        _ = h.key(non_mutating_key);
        h.advance_ms(100);
        let _rx = h.open_bash_perm("echo noop");
        assert!(!h.is_guarded(), "case `{name}` must not arm guard");
        assert_eq!(h.app.permission_guard_expiry(), None, "case `{name}`");
    }
}

#[test]
fn permission_typing_guard_steer_shell_and_trigger_submits() {
    type HarnessSetup = fn(&mut GuardHarness);

    // SteerInterrupt clears recency when submitted and preserves it on no-op.
    let mut busy = GuardHarness::new();
    busy.app.submit_user_message("running".into(), Vec::new());
    _ = busy.key(key('x'));
    busy.advance_ms(20);
    assert!(matches!(
        busy.key(ctrl(KeyCode::Enter)),
        Some(AppAction::Steer {
            mode: SteeringMode::Interrupt,
            ..
        })
    ));
    busy.advance_ms(30);
    let _rx = busy.open_bash_perm("echo after-steer");
    assert!(
        !busy.is_guarded(),
        "submitted SteerInterrupt must clear recency"
    );

    let noop_cases: &[(&str, HarnessSetup)] = &[
        ("idle", |h| {
            _ = h.key(key('x'));
        }),
        ("manual_compacting", |h| {
            h.app.submit_user_message("running".into(), Vec::new());
            h.app.begin_manual_compaction();
            _ = h.key(key('x'));
        }),
        ("busy_empty", |h| {
            h.app.submit_user_message("running".into(), Vec::new());
            _ = h.key(key('x'));
            h.advance_ms(10);
            _ = h.key(key(KeyCode::Backspace));
        }),
    ];
    for &(name, setup) in noop_cases {
        let mut h = GuardHarness::new();
        setup(&mut h);
        h.advance_ms(20);
        assert_eq!(h.key(ctrl(KeyCode::Enter)), None, "case `{name}`");
        h.advance_ms(30);
        let _rx = h.open_bash_perm("echo after-noop-steer");
        assert!(h.is_guarded(), "case `{name}` must preserve recency");
    }

    // Shell submit: bare `!` preserves recency, `!echo hi` clears it.
    let mut bare_bang = GuardHarness::new();
    _ = bare_bang.key(key('!'));
    bare_bang.advance_ms(20);
    assert_eq!(bare_bang.key(key(KeyCode::Enter)), None);
    bare_bang.advance_ms(30);
    let _rx = bare_bang.open_bash_perm("echo after-bare-bang");
    assert!(bare_bang.is_guarded());

    let mut shell_ok = GuardHarness::new();
    shell_ok.type_str("!echo hi");
    shell_ok.advance_ms(20);
    assert!(matches!(
        shell_ok.key(key(KeyCode::Enter)),
        Some(AppAction::RunShell { command, .. }) if command == "echo hi"
    ));
    shell_ok.advance_ms(50);
    let _rx = shell_ok.open_bash_perm("echo after-shell");
    assert!(!shell_ok.is_guarded());

    // Completion: Tab and non-command `$rev` Enter arm, whereas line-start `/he` Enter clears.
    for (name, typed, accept_key, expected_input) in [
        ("Tab trigger", "/he", key(KeyCode::Tab), "/help "),
        (
            "skill Enter trigger",
            "please $rev",
            key(KeyCode::Enter),
            "please $review ",
        ),
    ] {
        let mut h = GuardHarness::from_app(app_with_review_skill());
        h.type_str(typed);
        assert!(h.app.active_trigger().is_some(), "case `{name}`");
        h.advance(PERMISSION_TYPING_RECENCY + Duration::from_millis(50));
        assert_eq!(h.key(accept_key), None, "case `{name}`");
        assert_eq!(h.app.input(), expected_input, "case `{name}`");
        h.advance_ms(50);
        let _rx = h.open_bash_perm("echo trigger");
        assert!(h.is_guarded(), "case `{name}` must arm guard");
    }

    let mut slash = GuardHarness::from_app(app_with_review_skill());
    slash.type_str("/he");
    assert!(slash.app.active_trigger().is_some());
    slash.advance_ms(50);
    assert_eq!(slash.key(key(KeyCode::Enter)), None);
    assert!(matches!(slash.app.overlay(), Some(Overlay::Help { .. })));
    assert_eq!(slash.key(key(KeyCode::Esc)), None);
    slash.advance_ms(50);
    let _rx = slash.open_bash_perm("echo after-slash-enter");
    assert!(!slash.is_guarded());
}

#[test]
fn permission_typing_guard_absorbs_decision_and_nav_keys_then_unlocks_at_expiry() {
    // Decision and navigation keys are absorbed without extending the guard window.
    let mut h = GuardHarness::new();
    _ = h.key(key('a'));
    let t_open = h.advance_ms(200);
    let mut rx = h.open_bash_perm("rm -rf /tmp/demo");
    assert!(h.is_guarded());
    assert_eq!(
        h.app.permission_guard_expiry(),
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
        assert_eq!(h.app.handle_key_at(key_event, t), None);
        assert!(h.app.has_active_permission_overlay());
        assert!(matches!(
            h.app.overlay(),
            Some(Overlay::Permission {
                selected: PermissionChoice::AllowOnce,
                ..
            })
        ));
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(
            h.app.permission_guard_expiry(),
            Some(t_open + PERMISSION_GUARD_WINDOW),
            "decision/nav key {key_event:?} must not extend guard"
        );
    }

    // Expire transitions once at deadline, then Enter confirms.
    let expected_expiry = t_open + PERMISSION_GUARD_WINDOW;
    assert!(
        !h.app
            .expire_permission_guard(t_open + Duration::from_millis(100))
    );
    assert!(h.app.expire_permission_guard(expected_expiry));
    assert_eq!(h.app.permission_guard_expiry(), None);
    assert!(
        !h.app
            .expire_permission_guard(expected_expiry + Duration::from_millis(10))
    );

    assert_eq!(h.app.handle_key_at(key('x'), expected_expiry), None);
    assert!(h.app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), None);
    assert_eq!(
        h.app.handle_key_at(key(KeyCode::Enter), expected_expiry),
        None
    );
    assert!(!h.app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_extends_on_typing_and_keymap_edits_and_blocks_shift_enter() {
    let cfg: KeybindingsConfig = toml::from_str(r#""kill-word-left" = "Alt+X""#)
        .expect("parse custom kill-word-left binding");
    let keymap = Keymap::from_config(&cfg).expect("build custom keymap");
    let mut burst = GuardHarness::from_app(test_app().with_keymap(keymap));
    _ = burst.key(key('t'));
    burst.advance_ms(50);
    let mut rx = burst.open_bash_perm("echo burst");

    for edit_key in [
        key('e'),
        key(KeyCode::Backspace),
        shift(KeyCode::Backspace),
        shift(KeyCode::Delete),
        ctrl('w'),
        alt(KeyCode::Backspace),
        ctrl(KeyCode::Backspace),
        ctrl('h'),
        alt('d'),
        ctrl('u'),
        ctrl('k'),
        ctrl('j'),
        alt('x'),
        shift(KeyCode::Enter),
    ] {
        let t = burst.advance_ms(100);
        assert_eq!(burst.key(edit_key), None);
        assert!(burst.app.has_active_permission_overlay());
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(
            burst.app.permission_guard_expiry(),
            Some(t + PERMISSION_GUARD_WINDOW),
            "edit key {edit_key:?} must extend active permission guard"
        );
    }

    burst.advance_ms(200);
    assert_eq!(burst.key(key('y')), None);
    assert_eq!(rx.try_recv().ok(), None);

    burst.advance(PERMISSION_GUARD_WINDOW);
    assert_eq!(burst.key(shift(KeyCode::Enter)), None);
    assert!(
        rx.try_recv().is_err(),
        "Shift+Enter must not confirm unlocked Permission"
    );
    assert_eq!(burst.key(key(KeyCode::Enter)), None);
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
    for (label, tool_name, args) in [
        (
            "ExitPlanMode",
            EXIT_PLAN_MODE_TOOL_NAME,
            json!({ "summary": "Ready to implement" }),
        ),
        ("allow_session=false", "bash", json!({})),
    ] {
        let mut h = GuardHarness::new();
        _ = h.key(key('x'));
        let t_open = h.advance_ms(100);
        let mut rx = enqueue_permission(&mut h.app, tool_name, args);

        if tool_name == EXIT_PLAN_MODE_TOOL_NAME {
            assert!(
                matches!(h.app.overlay(), Some(Overlay::Confirm { .. })),
                "{label}"
            );
        } else {
            assert!(
                matches!(
                    h.app.overlay(),
                    Some(Overlay::Permission {
                        allow_session: false,
                        ..
                    })
                ),
                "{label}"
            );
        }
        assert!(h.is_guarded(), "{label}");

        let initial_expiry = Some(t_open + PERMISSION_GUARD_WINDOW);
        for key_event in [shift('Y'), shift('N')] {
            h.advance_ms(50);
            assert_eq!(h.key(key_event), None);
            assert_eq!(h.app.permission_guard_expiry(), initial_expiry, "{label}");
            assert_eq!(rx.try_recv().ok(), None);
        }
        for key_event in [key('a'), key('d'), key(KeyCode::Delete)] {
            let t = h.advance_ms(50);
            assert_eq!(h.key(key_event), None);
            assert_eq!(
                h.app.permission_guard_expiry(),
                Some(t + PERMISSION_GUARD_WINDOW),
                "{label}"
            );
            assert_eq!(rx.try_recv().ok(), None);
        }

        h.advance_ms(50);
        assert_eq!(h.key(ctrl('c')), None, "{label}: Ctrl+C must bypass guard");
        assert!(!h.app.has_active_permission_overlay());
        assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Deny));
    }

    let mut click = GuardHarness::new();
    _ = click.key(key('x'));
    click.advance_ms(100);
    let mut rx = click.open_bash_perm("echo click");
    assert!(click.is_guarded());

    let mut hit_map = HitMap::default();
    hit_map.push(
        ratatui::layout::Rect::new(0, 0, 20, 3),
        HitTarget::PermissionButton(PermissionChoice::AllowOnce),
    );
    click.app.set_hit_map(hit_map);
    let click_at = click.advance_ms(50);
    assert_eq!(left_click_at(&mut click.app, 2, 1, click_at), None);
    assert!(!click.app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_paste_arms_extends_and_clears_after_expiry() {
    type AppSetup = fn(&mut App);
    let arm_cases: &[(&str, AppSetup)] = &[
        ("composer", |_| {}),
        ("side_chat", |app| {
            app.open_side_chat(None, "Side".into(), Vec::new(), 0);
        }),
    ];
    for &(name, setup) in arm_cases {
        let mut h = GuardHarness::new();
        setup(&mut h.app);
        h.paste("pasted text");
        h.advance_ms(50);
        let _rx = h.open_bash_perm("echo paste-arm");
        assert!(h.is_guarded(), "case `{name}`: paste must arm guard");
    }

    // Empty paste does not extend, non-empty paste extends, and late paste after expiry clears.
    let mut guarded = GuardHarness::new();
    _ = guarded.key(key('a'));
    let t_perm = guarded.advance_ms(100);
    let _rx = guarded.open_bash_perm("echo paste-extend");

    let initial_expiry = Some(t_perm + PERMISSION_GUARD_WINDOW);
    guarded.advance_ms(100);
    guarded.paste("");
    assert_eq!(guarded.app.permission_guard_expiry(), initial_expiry);

    let t_paste = guarded.advance_ms(100);
    guarded.paste("burst");
    assert_eq!(
        guarded.app.permission_guard_expiry(),
        Some(t_paste + PERMISSION_GUARD_WINDOW)
    );

    guarded.advance(PERMISSION_GUARD_WINDOW + Duration::from_millis(10));
    guarded.paste("late");
    assert_eq!(guarded.app.permission_guard_expiry(), None);
    assert!(!guarded.is_guarded());

    // Paste on an unguarded overlay never arms a new guard.
    let mut unguarded = GuardHarness::new();
    let _rx = unguarded.open_bash_perm("echo paste-unguarded");
    assert_eq!(unguarded.app.permission_guard_expiry(), None);
    unguarded.advance_ms(50);
    unguarded.paste("burst");
    assert_eq!(unguarded.app.permission_guard_expiry(), None);
    assert!(!unguarded.is_guarded());
}

#[test]
fn permission_typing_guard_covers_side_chat_surface() {
    // Side Chat: typing arms, mutating key arms, non-mutating key ignores, submit clears,
    // streaming Enter preserves recency.
    let mut side = GuardHarness::new();
    side.app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    _ = side.key(key('s'));
    let t_open = side.advance_ms(100);
    let mut rx = side.open_bash_perm("echo side");
    assert!(side.is_guarded());
    assert_eq!(
        side.app
            .handle_key_at(key('y'), t_open + Duration::from_millis(100)),
        None
    );
    assert_eq!(rx.try_recv().ok(), None);
    assert_eq!(
        side.app
            .handle_key_at(key('y'), t_open + PERMISSION_GUARD_WINDOW),
        None
    );
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    side.advance(PERMISSION_GUARD_WINDOW + Duration::from_millis(50));
    _ = side.key(key('q'));
    side.advance_ms(20);
    assert!(matches!(
        side.key(key(KeyCode::Enter)),
        Some(AppAction::SubmitSideChat { .. })
    ));
    side.advance_ms(20);
    let mut rx2 = side.open_bash_perm("echo after-side-submit");
    assert!(!side.is_guarded());
    assert_eq!(side.key(key('y')), None);
    assert_eq!(rx2.try_recv().ok(), Some(PermissionDecision::Allow));

    // Side Chat Enter while streaming is a no-op and preserves recency.
    _ = side.key(key('a'));
    side.advance_ms(10);
    assert_eq!(side.key(key(KeyCode::Enter)), None);
    side.advance_ms(20);
    let _rx3 = side.open_bash_perm("echo after-streaming-side-enter");
    assert!(side.is_guarded());

    // Side Chat mutating vs non-mutating edit keys.
    for (name, edit_key, expect_guarded) in [
        ("Side Backspace", key(KeyCode::Backspace), true),
        ("Side Left", key(KeyCode::Left), false),
    ] {
        let mut h = GuardHarness::new();
        h.app.open_side_chat(None, "Side".into(), Vec::new(), 0);
        h.paste("hello");
        h.advance(PERMISSION_TYPING_RECENCY + Duration::from_millis(50));
        _ = h.key(edit_key);
        h.advance_ms(100);
        let _rx = h.open_bash_perm("echo side-key");
        assert_eq!(h.is_guarded(), expect_guarded, "case `{name}`");
    }
}

#[test]
fn permission_typing_guard_covers_subagent_and_resume_surfaces() {
    // Subagent composer: typing arms, empty Enter preserves, non-empty Enter clears.
    let make_subagent = || {
        let mut h = GuardHarness::new();
        h.app.apply_team_event(spawn_subagent_event(
            "worker",
            "run task",
            TeammateState::Running,
        ));
        assert!(h.app.focus_subagent("worker"));
        h
    };
    let enqueue_worker_perm = |app: &mut App, cmd: &str| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.enqueue_permission_request(
            PendingPermissionRequest::new(
                "bash",
                json!({ "command": cmd }),
                Some("allow bash".into()),
                tx,
            )
            .with_target(crate::app::SessionTarget::Subagent("worker".into())),
        );
        rx
    };

    let mut sub_typed = make_subagent();
    assert_eq!(sub_typed.key(key('h')), None);
    sub_typed.advance_ms(100);
    let _rx = enqueue_worker_perm(&mut sub_typed.app, "echo subagent-typed");
    assert!(sub_typed.is_guarded());

    let mut sub_empty = make_subagent();
    _ = sub_empty.key(key('h'));
    sub_empty.advance_ms(20);
    _ = sub_empty.key(key(KeyCode::Backspace));
    sub_empty.advance_ms(20);
    assert_eq!(sub_empty.key(key(KeyCode::Enter)), None);
    sub_empty.advance_ms(60);
    let _rx = enqueue_worker_perm(&mut sub_empty.app, "echo subagent-empty-enter");
    assert!(sub_empty.is_guarded());

    let mut sub_sent = make_subagent();
    sub_sent.type_str("hi");
    sub_sent.advance_ms(20);
    assert_eq!(
        sub_sent.key(key(KeyCode::Enter)),
        Some(AppAction::SendSubagentMessage {
            to: "worker".into(),
            body: "hi".into(),
        })
    );
    sub_sent.advance_ms(80);
    let _rx = enqueue_worker_perm(&mut sub_sent.app, "echo subagent-submitted");
    assert!(!sub_sent.is_guarded());

    // Resume picker: query typing and rename draft arm, and rename submit clears.
    let open_resume = || {
        let (mut app, store) = test_app_with_sessions([
            SessionSeed::new("s-cur").working_dir("/repo/ox"),
            SessionSeed::new("s-other")
                .title("Other")
                .working_dir("/repo/ox"),
        ]);
        app = app.with_cwd("/repo/ox").with_session_id("s-cur");
        let mut h = GuardHarness::from_app(app);
        h.type_str("/resume");
        assert_eq!(h.key(key(KeyCode::Enter)), None);
        h.advance_ms(50);
        (h, store)
    };

    let (mut rq, _store) = open_resume();
    assert_eq!(rq.key(key('o')), None);
    rq.advance_ms(50);
    let _rx = rq.open_bash_perm("echo resume-query");
    assert!(rq.is_guarded());

    let (mut rr, _store) = open_resume();
    assert_eq!(rr.key(ctrl('r')), None);
    rr.advance_ms(10);
    assert_eq!(rr.key(key('!')), None);
    rr.advance_ms(40);
    let _rx = rr.open_bash_perm("echo resume-rename");
    assert!(rr.is_guarded());

    let (mut rs, store) = open_resume();
    assert_eq!(rs.key(ctrl('r')), None);
    rs.advance_ms(10);
    assert_eq!(rs.key(key('!')), None);
    rs.advance_ms(10);
    assert_eq!(rs.key(key(KeyCode::Enter)), None);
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
    rs.advance_ms(30);
    let _rx = rs.open_bash_perm("echo resume-rename-submit");
    assert!(!rs.is_guarded());
}

#[test]
fn permission_typing_guard_queue_promotion_and_non_leak() {
    // Queued permission promoted after non-permission overlay closes: recent arms, stale and
    // command-cleared do not.
    let mut recent = GuardHarness::new();
    _ = recent.key(key('a'));
    recent
        .app
        .open_overlay(Overlay::info("Info", "Details", false));
    let _rx = recent.open_bash_perm("echo queued-recent");
    assert!(!recent.app.has_active_permission_overlay());
    let t_close = recent.advance_ms(200);
    assert_eq!(recent.key(key(KeyCode::Esc)), None);
    assert!(recent.app.has_active_permission_overlay());
    assert!(recent.is_guarded());
    assert_eq!(
        recent.app.permission_guard_expiry(),
        Some(t_close + PERMISSION_GUARD_WINDOW)
    );

    let mut stale = GuardHarness::new();
    _ = stale.key(key('a'));
    stale
        .app
        .open_overlay(Overlay::info("Info", "Details", false));
    let mut stale_rx = stale.open_bash_perm("echo queued-stale");
    stale.advance(PERMISSION_TYPING_RECENCY);
    assert_eq!(stale.key(key(KeyCode::Esc)), None);
    assert!(stale.app.has_active_permission_overlay());
    assert!(!stale.is_guarded());
    assert_eq!(stale.app.permission_guard_expiry(), None);
    assert_eq!(stale.key(key('y')), None);
    assert_eq!(stale_rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut cleared = GuardHarness::new();
    cleared
        .app
        .commands_mut()
        .register("pick", "Pick an option", |_| {
            CommandEffect::Local(LocalEffect::OpenOverlay(Overlay::select(
                "Options",
                ["one"],
            )))
        });
    cleared.type_str("/pick");
    cleared.advance_ms(20);
    assert_eq!(cleared.key(key(KeyCode::Enter)), None);
    let mut cleared_rx = cleared.open_bash_perm("echo queued-cleared");
    cleared.advance_ms(80);
    assert_eq!(cleared.key(key(KeyCode::Esc)), None);
    assert!(cleared.app.has_active_permission_overlay());
    assert!(!cleared.is_guarded());
    assert_eq!(cleared.key(key('y')), None);
    assert_eq!(cleared_rx.try_recv().ok(), Some(PermissionDecision::Allow));

    // Guard does not leak from a resolved permission to the next queued permission.
    let mut pair = GuardHarness::new();
    _ = pair.key(key('t'));
    pair.advance_ms(100);
    let mut rx1 = pair.open_bash_perm("echo first");
    let mut rx2 = pair.open_bash_perm("echo second");
    assert!(pair.is_guarded());
    pair.advance_ms(100);
    assert_eq!(pair.key(ctrl('c')), None);
    assert_eq!(rx1.try_recv().ok(), Some(PermissionDecision::Deny));
    assert!(pair.app.has_active_permission_overlay());
    assert!(!pair.is_guarded());
    assert_eq!(pair.key(key('y')), None);
    assert_eq!(rx2.try_recv().ok(), Some(PermissionDecision::Allow));
}

struct GuardHarness {
    app: App,
    now: Instant,
}

impl GuardHarness {
    fn new() -> Self {
        Self::from_app(test_app())
    }

    fn from_app(mut app: App) -> Self {
        let now = Instant::now();
        app.set_task_clock_override(Some(now));
        Self { app, now }
    }

    fn advance(&mut self, delta: Duration) -> Instant {
        self.now += delta;
        self.app.set_task_clock_override(Some(self.now));
        self.now
    }

    fn advance_ms(&mut self, ms: u64) -> Instant {
        self.advance(Duration::from_millis(ms))
    }

    fn key(&mut self, ev: KeyEvent) -> Option<AppAction> {
        self.app.handle_key_at(ev, self.now)
    }

    fn type_str(&mut self, text: &str) {
        for ch in text.chars() {
            _ = self.key(key(ch));
        }
    }

    fn paste(&mut self, text: &str) {
        self.app.handle_paste_at(text.to_owned(), self.now);
    }

    fn open_bash_perm(&mut self, cmd: &str) -> tokio::sync::oneshot::Receiver<PermissionDecision> {
        enqueue_bash_permission(&mut self.app, cmd)
    }

    fn is_guarded(&self) -> bool {
        self.app.is_permission_guard_active(self.now)
    }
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
    assert_eq!(list.items[0].label, "catppuccin-mocha (active)");
    assert!(list.items.iter().any(|item| item.label == "ocean (custom)"));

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
            && notice.message.contains(r#"theme = "ocean""#)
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
    let mut app = app_with_review_skill();

    // `/help skill` opens pre-populated and ranks Skill entries ahead of description mentions.
    type_text(&mut app, "/help skill");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    let Some(overlay) = app.overlay() else {
        panic!("expected help overlay");
    };
    let filtered = overlay.filtered_help_entries();
    assert_eq!(filtered[0].source, HelpSource::Skill);
    assert!(
        filtered
            .iter()
            .any(|e| e.name == "/skills:review" && e.action.is_some())
    );

    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 24)).expect("terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("draw help overlay");
    let now = Instant::now();

    // Clicking an actionable skill row prefills `/<skill> `.
    let (review_col, review_row) =
        crate::test_support::find_text(terminal.backend().buffer(), "/skills:review");
    assert_eq!(left_click_at(&mut app, review_col, review_row, now), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "/skills:review ");

    // Selecting an immediate no-arg command (`/palette`) runs it directly.
    app.open_help_overlay(Some("palette"));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Select { .. })));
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
fn question_mark_opens_help_on_empty_composer_and_inserts_when_non_empty_or_pasted() {
    for event in [key('?'), shift('?')] {
        let mut app = test_app();
        assert_eq!(app.handle_key(event), None, "{event:?}");
        assert!(
            matches!(app.overlay(), Some(Overlay::Help { .. })),
            "{event:?}"
        );
        assert!(app.input().is_empty(), "{event:?}");
        assert!(matches!(
            app.overlay(),
            Some(Overlay::Help { list, .. })
                if list.items.iter().any(|entry| {
                    entry.source == HelpSource::Keybinding
                        && entry.shortcut.as_deref() == Some("?")
                })
        ));
    }

    let mut app = test_app();
    type_text(&mut app, "why");
    assert_eq!(app.handle_key(key('?')), None);
    assert!(app.overlay().is_none());
    assert_eq!(app.input(), "why?");

    let mut pasted = test_app();
    pasted.handle_paste("?".into());
    assert!(pasted.overlay().is_none());
    assert_eq!(pasted.input(), "?");
}

#[test]
fn question_mark_opens_help_from_task_strip_dock_panes_and_empty_side_chat() {
    for event in [key('?'), shift('?')] {
        let mut task_app = test_app();
        task_app.apply_team_event(spawn_subagent_event(
            "worker",
            "task",
            TeammateState::Running,
        ));
        assert!(task_app.focus_task_strip());
        assert_eq!(task_app.handle_key(event), None, "{event:?}");
        assert!(
            matches!(task_app.overlay(), Some(Overlay::Help { .. })),
            "TaskStrip {event:?}"
        );

        let mut agents_app = test_app();
        agents_app.toggle_agents_pane();
        assert!(agents_app.is_agents_pane_focused());
        assert_eq!(agents_app.handle_key(event), None, "{event:?}");
        assert!(
            matches!(agents_app.overlay(), Some(Overlay::Help { .. })),
            "AgentsPane {event:?}"
        );
        assert_eq!(agents_app.handle_key(key(KeyCode::Esc)), None, "{event:?}");
        assert!(agents_app.overlay().is_none(), "AgentsPane {event:?}");
        assert!(agents_app.is_agents_pane_focused(), "AgentsPane {event:?}");

        let mut diff_app = test_app();
        _ = diff_app.open_diff_pane(true);
        assert!(diff_app.is_diff_pane_focused());
        assert_eq!(diff_app.handle_key(event), None, "{event:?}");
        assert!(
            matches!(diff_app.overlay(), Some(Overlay::Help { .. })),
            "DiffPane {event:?}"
        );
        assert_eq!(diff_app.handle_key(key(KeyCode::Esc)), None, "{event:?}");
        assert!(diff_app.overlay().is_none(), "DiffPane {event:?}");
        assert!(diff_app.is_diff_pane_focused(), "DiffPane {event:?}");
    }

    let mut side_app = test_app();
    side_app.open_side_chat(None, "Review".into(), Vec::new(), 0);
    assert!(side_app.is_side_chat_focused());
    assert_eq!(side_app.handle_key(key('?')), None);
    assert!(matches!(side_app.overlay(), Some(Overlay::Help { .. })));
    assert_eq!(side_app.handle_key(key(KeyCode::Esc)), None);
    assert!(side_app.overlay().is_none());
    assert!(side_app.is_side_chat_focused());

    type_text(&mut side_app, "why");
    assert_eq!(side_app.handle_key(key('?')), None);
    assert!(side_app.overlay().is_none());
    assert_eq!(
        side_app.side_chat().expect("side chat").input.as_str(),
        "why?"
    );
}

#[test]
fn overlay_prefill_focuses_composer_when_opened_from_dock_panes() {
    type FocusPane = fn(&mut App);

    let panes: [(&str, FocusPane); 3] = [
        ("Agents", App::toggle_agents_pane),
        ("Diff", |app| {
            _ = app.open_diff_pane(true);
        }),
        ("SideChat", |app| {
            app.open_side_chat(None, "Review".into(), Vec::new(), 0);
        }),
    ];

    for (name, focus_pane) in panes {
        let mut help_app = test_app();
        focus_pane(&mut help_app);
        assert!(
            matches!(
                help_app.focus_target(),
                FocusTarget::Normal(NormalFocus::Dock(_))
            ),
            "{name} help setup"
        );
        assert_eq!(help_app.handle_key(key('?')), None, "{name} help");
        type_text(&mut help_app, "/btw");
        assert_eq!(
            help_app.handle_key(key(KeyCode::Enter)),
            None,
            "{name} help"
        );
        assert!(help_app.overlay().is_none(), "{name} help");
        assert_eq!(help_app.input(), "/btw ", "{name} help");
        assert_eq!(
            help_app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary),
            "{name} help"
        );

        let mut palette_app = test_app();
        focus_pane(&mut palette_app);
        palette_app.open_palette();
        type_text(&mut palette_app, "/btw");
        assert_eq!(
            palette_app.handle_key(key(KeyCode::Enter)),
            None,
            "{name} palette"
        );
        assert!(palette_app.overlay().is_none(), "{name} palette");
        assert_eq!(palette_app.input(), "/btw ", "{name} palette");
        assert_eq!(
            palette_app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary),
            "{name} palette"
        );

        let mut reverse_app = test_app();
        focus_pane(&mut reverse_app);
        reverse_app.open_overlay_with_kind(
            Overlay::select("Reverse search", ["previous prompt"]),
            OverlayKind::ReverseSearch {
                raw_entries: vec!["previous prompt".into()],
                all_projects: false,
            },
        );
        assert_eq!(
            reverse_app.handle_key(key(KeyCode::Enter)),
            None,
            "{name} reverse_search"
        );
        assert!(reverse_app.overlay().is_none(), "{name} reverse_search");
        assert_eq!(
            reverse_app.input(),
            "previous prompt",
            "{name} reverse_search"
        );
        assert_eq!(
            reverse_app.focus_target(),
            FocusTarget::Normal(NormalFocus::Primary),
            "{name} reverse_search"
        );
    }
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
fn format_permission_arguments_filters_orders_and_preserves_full_payload() {
    assert_eq!(format_permission_arguments(&serde_json::Value::Null), None);
    assert_eq!(format_permission_arguments(&json!({})), None);
    assert_eq!(
        format_permission_arguments(&json!({
            "empty_str": "   ",
            "empty_arr": [],
            "empty_obj": {},
            "null_val": null
        })),
        None
    );

    let ordered = format_permission_arguments(&json!({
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
            zeta: true"#
        }
    );

    let long_utf8 = "测".repeat(250);
    let full_long = format_permission_arguments(&json!({
        "command": long_utf8
    }))
    .expect("full long argument");
    assert_eq!(full_long, format!("command: {long_utf8}"));

    let many_lines = indoc! {"
        l1
        l2
        l3
        l4
        l5
        l6"
    };
    let full_lines = format_permission_arguments(&json!({
        "query": many_lines
    }))
    .expect("full multiline argument");
    assert_eq!(full_lines, format!("query: {many_lines}"));

    assert_eq!(
        format_permission_arguments(&json!(["raw", 1])),
        Some(r#"["raw",1]"#.to_owned())
    );
}

#[test]
fn host_select_handles_selection_custom_value_and_cancel() {
    let mut app = test_app();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.open_host_select(
        HostSelectParams {
            title: "Custom Picker".into(),
            placeholder: Some("Search items...".into()),
            items: vec![
                HostSelectItem {
                    id: "cmd:compact".into(),
                    label: "/compact".into(),
                    description: Some("Compact history".into()),
                    shortcut: None,
                    group: Some("Commands".into()),
                },
                HostSelectItem {
                    id: "act:expand".into(),
                    label: "toggle-expand".into(),
                    description: Some("Toggle expand".into()),
                    shortcut: Some("Ctrl+O".into()),
                    group: Some("Actions".into()),
                },
            ],
            allow_custom: true,
            session_id: None,
        },
        tx,
    );

    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select {
            title,
            placeholder,
            allow_custom: true,
            ..
        }) if title == "Custom Picker" && placeholder.as_deref() == Some("Search items...")
    ));

    _ = app.handle_key(key(KeyCode::Down));
    _ = app.handle_key(key(KeyCode::Enter));
    assert!(app.overlay().is_none());
    assert_eq!(
        rx.try_recv().expect("host select reply"),
        HostSelectResult {
            selected_id: Some("act:expand".into()),
            custom_value: None,
            cancelled: false,
            unsupported: false,
        }
    );

    let (tx2, mut rx2) = tokio::sync::oneshot::channel();
    app.open_host_select(
        HostSelectParams {
            title: "Custom Input".into(),
            placeholder: None,
            items: vec![HostSelectItem {
                id: "one".into(),
                label: "Alpha".into(),
                description: None,
                shortcut: None,
                group: None,
            }],
            allow_custom: true,
            session_id: None,
        },
        tx2,
    );
    type_text(&mut app, "freeform");
    _ = app.handle_key(key(KeyCode::Enter));
    assert_eq!(
        rx2.try_recv().expect("custom value reply"),
        HostSelectResult {
            selected_id: None,
            custom_value: Some("freeform".into()),
            cancelled: false,
            unsupported: false,
        }
    );

    let (tx3, mut rx3) = tokio::sync::oneshot::channel();
    app.open_host_select(
        HostSelectParams {
            title: "Cancel Me".into(),
            placeholder: None,
            items: Vec::new(),
            allow_custom: false,
            session_id: None,
        },
        tx3,
    );
    _ = app.handle_key(key(KeyCode::Esc));
    assert_eq!(
        rx3.try_recv().expect("cancelled reply"),
        HostSelectResult::cancelled()
    );
}

#[test]
fn host_select_guards_permission_fullscreen_displacement_cancel_and_teardown() {
    let sample_params = || HostSelectParams {
        title: "Pick".into(),
        placeholder: None,
        items: vec![HostSelectItem {
            id: "a".into(),
            label: "Alpha".into(),
            description: None,
            shortcut: None,
            group: None,
        }],
        allow_custom: false,
        session_id: None,
    };

    // Permission prompt preemption rejects host/select immediately.
    let mut perm_app = test_app();
    let _perm_rx = enqueue_bash_permission(&mut perm_app, "ls");
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    perm_app.open_host_select(sample_params(), tx);
    assert_eq!(
        rx.try_recv().expect("permission preemption reply"),
        HostSelectResult::cancelled()
    );
    assert!(perm_app.has_active_permission_overlay());

    // Fullscreen view open rejects host/select immediately.
    let mut fs_app = test_app();
    let view = crate::render::plugin_view_types::CachedPluginView::from_value(json!({
        "title": "Stats",
        "tabs": [{ "id": "t", "label": "Tab", "lines": ["row"] }]
    }))
    .expect("valid view");
    fs_app.open_plugin_view(
        "stats".into(),
        "stats".into(),
        view,
        String::new(),
        (80, 24),
    );
    let (fs_tx, mut fs_rx) = tokio::sync::oneshot::channel();
    fs_app.open_host_select(sample_params(), fs_tx);
    assert_eq!(
        fs_rx.try_recv().expect("fullscreen rejection reply"),
        HostSelectResult::cancelled()
    );
    assert!(fs_app.overlay().is_none());

    // Replacing an active host/select cancels the previous caller.
    let mut app = test_app();
    let (first_tx, mut first_rx) = tokio::sync::oneshot::channel();
    app.open_host_select(sample_params(), first_tx);
    app.open_overlay(Overlay::info("Notice", "displaced", false));
    assert_eq!(
        first_rx.try_recv().expect("displacement cancel reply"),
        HostSelectResult::cancelled()
    );

    // Teardown cancels an active host/select.
    let (teardown_tx, mut teardown_rx) = tokio::sync::oneshot::channel();
    app.open_host_select(sample_params(), teardown_tx);
    app.cancel_pending_host_select();
    assert!(app.overlay().is_none());
    assert_eq!(
        teardown_rx.try_recv().expect("teardown cancel reply"),
        HostSelectResult::cancelled()
    );

    // Dropping the caller receiver causes prune_cancelled_host_select to dismiss the overlay.
    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
    app.open_host_select(sample_params(), drop_tx);
    assert!(!app.prune_cancelled_host_select());
    drop(drop_rx);
    assert!(app.prune_cancelled_host_select());
    assert!(app.overlay().is_none());
}

#[test]
fn host_list_commands_returns_live_commands_and_allowlisted_actions() {
    let app = app_with_review_skill();
    let (tx, mut rx) = tokio::sync::oneshot::channel();

    app.handle_host_list_commands(tx);

    let catalog = rx.try_recv().expect("list_commands reply");
    assert!(
        catalog
            .commands
            .iter()
            .any(|cmd| cmd.name == "compact" && cmd.source == "built_in")
    );
    assert!(
        catalog
            .commands
            .iter()
            .any(|cmd| cmd.name == "skills:review" && cmd.source == "skill")
    );
    assert!(
        catalog
            .actions
            .iter()
            .any(|act| act.id == CommandId::ToggleExpand.name() && act.shortcut.is_some())
    );
    assert!(
        !catalog
            .actions
            .iter()
            .any(|act| act.id == CommandId::Quit.name() || act.id == CommandId::OpenPalette.name())
    );
}

#[test]
fn open_overlay_closes_fullscreen_so_permission_prompts_are_not_stalled() {
    let mut app = test_app();
    let view = crate::render::plugin_view_types::CachedPluginView::from_value(json!({
        "title": "Stats",
        "tabs": [{ "id": "t", "label": "Tab", "lines": ["row"] }]
    }))
    .expect("valid view");
    app.open_plugin_view(
        "stats".into(),
        "stats".into(),
        view,
        String::new(),
        (80, 24),
    );
    assert!(app.fullscreen().is_some());

    app.open_overlay(Overlay::info("Plugin output", "done", false));

    assert!(app.fullscreen().is_none());
    assert!(app.overlay().is_some());

    let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "ls" }),
        None,
        reply_tx,
    ));
    assert!(app.active_permission_prompt().is_none());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.has_active_permission_overlay());
    assert!(app.active_permission_prompt().is_some());
}

#[test]
fn open_overlay_while_fullscreen_has_queued_permission_preserves_queue_until_dismiss() {
    let mut app = test_app();
    let view = crate::render::plugin_view_types::CachedPluginView::from_value(json!({
        "title": "Stats",
        "tabs": [{ "id": "t", "label": "Tab", "lines": ["row"] }]
    }))
    .expect("valid view");
    app.open_plugin_view(
        "stats".into(),
        "stats".into(),
        view,
        String::new(),
        (80, 24),
    );
    let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
    app.permissions
        .queued
        .push_back(PendingPermissionRequest::new(
            "bash",
            json!({ "command": "ls" }),
            None,
            reply_tx,
        ));

    app.open_overlay(Overlay::info("Plugin output", "done", false));

    assert!(app.fullscreen().is_none());
    assert!(app.overlay().is_some());
    assert!(
        app.active_permission_prompt().is_none(),
        "closing fullscreen inside replace_overlay must not promote a queued permission beneath the new overlay"
    );
    assert!(
        app.pending_permission_for(&crate::app::SessionTarget::Root)
            .is_some(),
        "queued permission must remain pending until the new overlay is dismissed"
    );

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(app.has_active_permission_overlay());
    assert!(app.active_permission_prompt().is_some());
    assert_eq!(app.handle_key(key('y')), None);
    assert_eq!(
        reply_rx.try_recv().expect("permission decision"),
        ox_core::hooks::PermissionDecision::Allow
    );
}

fn app_with_review_skill() -> App {
    let mut app = test_app();
    app.set_daemon_commands(vec![DaemonCommandSpec {
        name: "skills:review".to_owned(),
        description: "Review changes".to_owned(),
        usage: None,
        requires_args: false,
        plugin_target: Some(PluginCommandTarget {
            plugin: "skills".to_owned(),
            command: "review".to_owned(),
        }),
        inline_trigger: Some("$".to_owned()),
    }]);
    app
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
