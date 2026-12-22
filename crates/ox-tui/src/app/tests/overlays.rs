use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, PermissionHandler};
use ox_core::client::StopReason;
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner, PermissionDecision};
use ox_core::message::Message;
use ox_core::permissions::{
    PermissionGateContext, PermissionRequest, SessionMode, evaluate_tool_permission,
};
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use ox_core::tools::EXIT_PLAN_MODE_TOOL_NAME;
use serde_json::json;
use tempfile::TempDir;

use super::super::{
    AppAction, PERMISSION_GUARD_WINDOW, PERMISSION_TYPING_RECENCY, TranscriptEntry,
};
use super::{ctrl, key, shift, test_app, type_text};
use crate::doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport};
use crate::input::command::CommandEffect;
use crate::input::inspector::InspectorStatus;
use crate::input::keymap::{CommandId, KeyChord};
use crate::input::overlay::{Overlay, OverlayOutcome, PermissionChoice};
use crate::notices::NoticeSeverity;
use crate::permissions::{PendingPermissionRequest, permission_channel};
use crate::render::hit_map::HitTarget;
use crate::style::config::{InputBorderStyle, TuiConfig};
use crate::style::theme::Theme;
use crate::test_support::buffer_text;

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
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Clear));
    app.clear_transcript();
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
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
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
        Some(TranscriptEntry::System(msg)) if msg == "usage: /doctor"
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
    assert!(body.contains("0 / 100.0K (0.0%)"), "initial body: {body}");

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
fn permission_typing_guard_allows_immediate_hotkeys_when_idle_submitted_or_stale() {
    let t0 = Instant::now();

    let mut idle_app = test_app();
    idle_app.set_task_clock_override(Some(t0));
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    idle_app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo hi" }),
        None,
        tx,
    ));
    assert!(!idle_app.is_permission_guard_active(t0));
    assert_eq!(idle_app.handle_key_at(key('y'), t0), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut submitted_app = test_app();
    submitted_app.set_task_clock_override(Some(t0));
    _ = submitted_app.handle_key_at(key('h'), t0);
    _ = submitted_app.handle_key_at(key(KeyCode::Enter), t0 + Duration::from_millis(50));
    let t_open = t0 + Duration::from_millis(100);
    submitted_app.set_task_clock_override(Some(t_open));
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    submitted_app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo hi" }),
        None,
        tx,
    ));
    assert!(!submitted_app.is_permission_guard_active(t_open));
    assert_eq!(submitted_app.handle_key_at(key('y'), t_open), None);
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));

    let mut stale_app = test_app();
    stale_app.set_task_clock_override(Some(t0));
    _ = stale_app.handle_key_at(key('h'), t0);
    let t_stale = t0 + PERMISSION_TYPING_RECENCY;
    stale_app.set_task_clock_override(Some(t_stale));
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    stale_app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo hi" }),
        None,
        tx,
    ));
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
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "rm -rf /tmp/demo" }),
        None,
        tx,
    ));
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
        assert_eq!(app.handle_key_at(key_event, t), None);
        assert!(app.has_active_permission_overlay());
        assert_eq!(rx.try_recv().ok(), None);
        assert_eq!(
            app.permission_guard_expiry(),
            Some(t_open + PERMISSION_GUARD_WINDOW)
        );
    }

    let t_unlock = t_open + PERMISSION_GUARD_WINDOW;
    assert!(!app.is_permission_guard_active(t_unlock));
    assert_eq!(app.handle_key_at(key('y'), t_unlock), None);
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
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo burst" }),
        None,
        tx,
    ));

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
fn permission_typing_guard_applies_to_exit_plan_mode_while_allowing_ctrl_c_and_mouse_click() {
    let t0 = Instant::now();

    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('x'), t0);
    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        EXIT_PLAN_MODE_TOOL_NAME,
        json!({ "summary": "Ready to implement" }),
        None,
        tx,
    ));
    assert!(matches!(app.overlay(), Some(Overlay::Confirm { .. })));
    assert!(app.is_permission_guard_active(t_open));

    assert_eq!(
        app.handle_key_at(key('y'), t_open + Duration::from_millis(100)),
        None
    );
    assert!(app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), None);

    assert_eq!(
        app.handle_key_at(ctrl('c'), t_open + Duration::from_millis(150)),
        None
    );
    assert!(!app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Deny));

    let mut click_app = test_app();
    click_app.set_task_clock_override(Some(t0));
    _ = click_app.handle_key_at(key('x'), t0);
    click_app.set_task_clock_override(Some(t_open));
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    click_app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo click" }),
        None,
        tx,
    ));
    assert!(click_app.is_permission_guard_active(t_open));

    let mut hit_map = crate::render::hit_map::HitMap::default();
    hit_map.push(
        ratatui::layout::Rect::new(0, 0, 20, 3),
        HitTarget::PermissionButton(PermissionChoice::AllowOnce),
    );
    click_app.set_hit_map(hit_map);
    assert_eq!(
        click_app.handle_mouse_at(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            t_open + Duration::from_millis(50),
        ),
        None
    );
    assert!(!click_app.has_active_permission_overlay());
    assert_eq!(rx.try_recv().ok(), Some(PermissionDecision::Allow));
}

#[test]
fn permission_typing_guard_does_not_leak_to_queued_followup_permission() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let (tx1, mut rx1) = tokio::sync::oneshot::channel();
    let (tx2, mut rx2) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo first" }),
        None,
        tx1,
    ));
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo second" }),
        None,
        tx2,
    ));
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
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo side" }),
        None,
        tx,
    ));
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
    let (tx2, mut rx2) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo after-side-submit" }),
        None,
        tx2,
    ));
    assert!(!app.is_permission_guard_active(t_after_submit));
    assert_eq!(app.handle_key_at(key('y'), t_after_submit), None);
    assert_eq!(rx2.try_recv().ok(), Some(PermissionDecision::Allow));
}
