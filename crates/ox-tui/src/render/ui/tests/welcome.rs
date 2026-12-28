use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use insta::assert_snapshot;
use ox_core::client::ReasoningEffort;
use ox_core::session::{SessionRecord, SessionStore};
use ox_core::skills::{Skill, SkillActivation, SkillMatchMode, SkillRegistry};
use ox_core::test_support::{SessionSeed, TEST_MODEL};
use tempfile::tempdir;

use super::{render_buffer, render_snapshot, render_snapshot_matrix, render_to_string};
use crate::app::{App, AppAction, PluginLoadKind};
use crate::input::keymap::{CommandId, KeyChord, Keymap};
use crate::input::overlay::Overlay;
use crate::render::hit_map::StatuslineSlashCommand;
use crate::style::config::{TuiConfig, load_builtin_tui_preset, resolve_tui_config};
use crate::test_support::{TEST_WALL_CLOCK_MS, find_text, mock_plugin, write_test_skill};

#[test]
fn welcome_screen_responsive_and_state_matrix() {
    let wide_app = welcome_app();

    let mut loading_app = App::new(TEST_MODEL)
        .with_app_version("0.3.0")
        .with_provider("google")
        .with_sandbox_enabled(false)
        .with_skills(&sample_skills(2));
    loading_app.set_wall_clock_ms_override(Some(TEST_WALL_CLOCK_MS));
    loading_app.begin_plugin_load(PluginLoadKind::Startup);

    let mut unavailable_app = App::new(TEST_MODEL)
        .with_app_version("0.3.0")
        .with_sandbox_enabled(false)
        .with_skills(&sample_skills(1));
    unavailable_app.set_wall_clock_ms_override(Some(TEST_WALL_CLOCK_MS));
    unavailable_app.set_plugin_count_override(Some(1));
    unavailable_app.mark_plugin_unavailable("broken-mcp".to_owned());

    let disabled_cfg = TuiConfig {
        show_welcome: false,
        ..TuiConfig::default()
    };
    let disabled_app = welcome_app().with_tui_config(disabled_cfg);

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
        .expect("resolve ascii config");
    let ascii_app = welcome_app().with_tui_config(ascii_cfg);

    let matrix = render_snapshot_matrix([
        ("wide_tall_100x20", render_snapshot(&wide_app, 100, 20)),
        ("wide_no_margin_100x14", render_snapshot(&wide_app, 100, 14)),
        (
            "loading_plugins_100x16",
            render_snapshot(&loading_app, 100, 16),
        ),
        (
            "unavailable_plugins_100x16",
            render_snapshot(&unavailable_app, 100, 16),
        ),
        ("medium_compact_64x12", render_snapshot(&wide_app, 64, 12)),
        ("height_compact_90x10", render_snapshot(&wide_app, 90, 10)),
        ("narrow_fallback_44x12", render_snapshot(&wide_app, 44, 12)),
        ("short_fallback_90x6", render_snapshot(&wide_app, 90, 6)),
        ("disabled_90x16", render_snapshot(&disabled_app, 90, 16)),
        ("ascii_100x18", render_snapshot(&ascii_app, 100, 18)),
    ]);
    assert_snapshot!(matrix);
}

#[test]
fn welcome_screen_keymap_variants() {
    let mut rebound_keymap = Keymap::default();
    rebound_keymap.unbind_command(CommandId::CycleSessionMode);
    rebound_keymap.bind(KeyChord::alt('p'), CommandId::CycleSessionMode);
    let rebound_app = welcome_app().with_keymap(rebound_keymap);

    let mut unbound_keymap = Keymap::default();
    unbound_keymap.unbind_command(CommandId::CycleSessionMode);
    let unbound_app = welcome_app().with_keymap(unbound_keymap);

    let matrix = render_snapshot_matrix([
        ("rebound_mode_key", render_snapshot(&rebound_app, 100, 16)),
        ("unbound_mode_key", render_snapshot(&unbound_app, 100, 16)),
    ]);
    assert_snapshot!(matrix);
}

#[test]
fn welcome_screen_is_ephemeral_and_preserves_history_invariant() {
    let mut app = welcome_app();
    let initial = render_to_string(&app, 100, 18);
    assert!(initial.contains("oxide-code v0.3.0"));
    assert_eq!(app.entries(), []);
    assert_eq!(app.messages(), []);

    app.submit_user_message("hello world".to_owned(), Vec::new());
    let after_turn = render_to_string(&app, 100, 18);
    assert!(!after_turn.contains("oxide-code v0.3.0"));
    assert!(after_turn.contains("hello world"));
    assert_eq!(app.messages().len(), 1);

    // `/clear-screen` hides earlier turns while keeping `hidden_turns() > 0`, so the welcome
    // screen stays hidden.
    app.clear_screen(Some(0));
    let after_clear_screen = render_to_string(&app, 100, 18);
    assert!(!after_clear_screen.contains("oxide-code v0.3.0"));
    assert!(after_clear_screen.contains("earlier turn hidden"));

    // `/clear` resets the transcript completely so the welcome screen reappears.
    app.clear_transcript();
    let after_clear = render_to_string(&app, 100, 18);
    assert!(after_clear.contains("oxide-code v0.3.0"));
}

#[test]
fn welcome_screen_click_recent_session_emits_switch_session_and_guards_stale_hits() {
    let mut app = welcome_app();
    let buf = render_buffer(&app, 100, 18);
    let (col, row) = find_text(&buf, "Unify overlay search and confirm UI");

    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(app.handle_mouse(down), None);
    assert_eq!(
        app.handle_mouse(up),
        Some(AppAction::SwitchSession("s-2".to_owned()))
    );

    // Submitting a turn dismisses the welcome screen, so a stale hit before the next redraw must
    // not emit `SwitchSession`.
    app.submit_user_message("started".to_owned(), Vec::new());
    assert_eq!(app.handle_mouse(down), None);
    assert_eq!(app.handle_mouse(up), None);
}

#[test]
fn welcome_screen_interactive_targets_dispatch_in_wide_and_compact_layouts() {
    // External statusline parser stays restricted to external statusline plugin commands.
    for internal in ["/doctor", "/help", "/help skill", "/plugin"] {
        assert_eq!(StatuslineSlashCommand::parse(internal), None, "{internal}");
    }

    let mut app = welcome_app();
    assert_eq!(click_welcome_text(&mut app, 100, 18, "(medium)"), None);
    assert!(
        matches!(app.overlay(), Some(Overlay::Select { title, .. }) if title == "Reasoning effort")
    );
    app.handle_key(KeyEvent::from(KeyCode::Esc));

    assert!(matches!(
        click_welcome_text(&mut app, 100, 18, "● sandbox"),
        Some(AppAction::RunDoctor { .. })
    ));
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
    app.handle_key(KeyEvent::from(KeyCode::Esc));

    assert_eq!(click_welcome_text(&mut app, 100, 18, "2 plugins"), None);
    assert!(matches!(app.overlay(), Some(Overlay::Inspector(_))));
    app.handle_key(KeyEvent::from(KeyCode::Esc));

    assert_eq!(click_welcome_text(&mut app, 100, 18, "3 skills"), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Help { list, .. }) if list.query == "skill"
    ));
    app.handle_key(KeyEvent::from(KeyCode::Esc));

    assert_eq!(click_welcome_text(&mut app, 100, 18, "/help"), None);
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Help { list, .. }) if list.query.is_empty()
    ));
    app.handle_key(KeyEvent::from(KeyCode::Esc));

    assert!(matches!(
        click_welcome_text(&mut app, 100, 18, "Shift+Tab"),
        Some(AppAction::SetSessionMode(_))
    ));

    // Clicking `!cmd` prefills `!` only when the composer is empty.
    assert_eq!(click_welcome_text(&mut app, 100, 18, "!cmd"), None);
    assert_eq!(app.input(), "!");
    app.set_input("existing draft".to_owned());
    assert_eq!(click_welcome_text(&mut app, 100, 18, "!cmd"), None);
    assert_eq!(app.input(), "existing draft");

    // Unavailable plugin links dispatch `/doctor` and `/plugin`.
    let mut unavailable_app = welcome_app();
    unavailable_app.mark_plugin_unavailable("broken-mcp".to_owned());
    assert!(matches!(
        click_welcome_text(&mut unavailable_app, 100, 18, "/doctor"),
        Some(AppAction::RunDoctor { .. })
    ));
    assert!(matches!(
        unavailable_app.overlay(),
        Some(Overlay::Inspector(_))
    ));
    unavailable_app.handle_key(KeyEvent::from(KeyCode::Esc));
    assert_eq!(
        click_welcome_text(&mut unavailable_app, 100, 18, "/plugin"),
        None
    );
    assert!(matches!(
        unavailable_app.overlay(),
        Some(Overlay::Inspector(_))
    ));

    // Compact layout preserves clickable identity and workspace spans.
    let mut compact_app = welcome_app();
    assert_eq!(
        click_welcome_text(&mut compact_app, 64, 12, "3 skills"),
        None
    );
    assert!(matches!(
        compact_app.overlay(),
        Some(Overlay::Help { list, .. }) if list.query == "skill"
    ));

    // Clicking a truncated ellipsis (Unicode or ASCII, including wide 2-column graphemes) must
    // not dispatch a clipped span's command.
    let mut wide_name_app = App::new("测试模型名称很长用于测试截断边界宽度验证测试模型名称很长")
        .with_app_version("0.3.0")
        .with_reasoning_effort(ReasoningEffort::Medium);
    assert_eq!(click_welcome_text(&mut wide_name_app, 54, 8, "…"), None);
    assert!(wide_name_app.overlay().is_none());

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
        .expect("resolve ascii config");
    let mut ascii_wide_app = App::new("测试模型名称很长用于测试截断边界宽度验证测试模型名称很长")
        .with_app_version("0.3.0")
        .with_reasoning_effort(ReasoningEffort::Medium)
        .with_tui_config(ascii_cfg);
    assert_eq!(click_welcome_text(&mut ascii_wide_app, 54, 8, "..."), None);
    assert!(ascii_wide_app.overlay().is_none());
}

fn click_welcome_text(app: &mut App, width: u16, height: u16, needle: &str) -> Option<AppAction> {
    let buf = render_buffer(app, width, height);
    let (col, row) = find_text(&buf, needle);
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert_eq!(app.handle_mouse(down), None);
    app.handle_mouse(up)
}

#[test]
fn welcome_screen_sanitizes_model_display_name_and_omits_provider_prefix() {
    let app = App::new(concat!("\x1b[31m", "model\nname\t1", "\x1b[0m"))
        .with_provider(concat!("\x1b[32m", "provider\r\nname", "\x1b[0m"))
        .with_cwd("/repo/ox");

    let rendered = render_to_string(&app, 100, 18);

    assert!(
        rendered.contains("model name 1"),
        "welcome identity must sanitize model display name:\n{rendered}"
    );
    assert!(
        !rendered.contains("provider name/"),
        "welcome identity must omit raw wire provider prefix:\n{rendered}"
    );
    assert!(
        !rendered.contains('\x1b'),
        "welcome identity must strip ANSI escapes:\n{rendered}"
    );
}

#[test]
fn welcome_screen_handles_blank_and_overlong_recent_session_titles() {
    let now = TEST_WALL_CLOCK_MS;
    let long_title = "Investigate long-running background task cancellation and diagnostic truncation across ultra-wide terminal layouts";
    let sessions = vec![
        SessionRecord {
            id: "s-blank".to_owned(),
            title: "   \t  ".to_owned(),
            model: TEST_MODEL.to_owned(),
            working_dir: "/repo/ox".to_owned(),
            parent_session_id: None,
            forked_from_seq: None,
            created_at: now - 60_000,
            updated_at: now - 30_000,
            archived_at: None,
            cost_micros: None,
        },
        SessionRecord {
            id: "s-long".to_owned(),
            title: long_title.to_owned(),
            model: TEST_MODEL.to_owned(),
            working_dir: "/repo/ox".to_owned(),
            parent_session_id: None,
            forked_from_seq: None,
            created_at: now - 120_000,
            updated_at: now - 60_000,
            archived_at: None,
            cost_micros: None,
        },
    ];
    let mut app = App::new(TEST_MODEL)
        .with_app_version("0.3.0")
        .with_recent_sessions(sessions);
    app.set_wall_clock_ms_override(Some(now));

    let rendered = render_to_string(&app, 100, 18);
    assert!(
        rendered.contains("(untitled)"),
        "blank title should render (untitled):\n{rendered}"
    );
    let long_row = rendered
        .lines()
        .find(|line| line.contains("Investigate long-running"))
        .expect("long session row");
    assert!(
        long_row.contains('…') && long_row.contains("1m ago"),
        "overlong title should truncate with ellipsis and keep right-aligned age: {long_row:?}"
    );
}

#[test]
fn welcome_screen_refreshes_recent_sessions_and_filters_active() {
    let store = SessionStore::open_in_memory().expect("open in-memory store");
    let mut seeded_ids = Vec::new();
    for (idx, cwd) in [
        "/repo/ox",
        "/repo/ox",
        "/repo/ox",
        "/repo/ox",
        "/repo/ox",
        "/repo/other",
    ]
    .into_iter()
    .enumerate()
    {
        let record = SessionSeed::new(format!("Session {idx}"))
            .working_dir(cwd)
            .seed_into(&store);
        let ts = TEST_WALL_CLOCK_MS + i64::try_from(idx).expect("small idx") * 60_000;
        store
            .set_updated_at(&record.id, ts)
            .expect("pin updated_at");
        seeded_ids.push(record.id);
    }
    let store = Arc::new(Mutex::new(store));

    let active_id = seeded_ids[4].clone();
    let mut app = App::new(TEST_MODEL)
        .with_cwd("/repo/ox")
        .with_session_store(Arc::clone(&store))
        .with_session_id(&active_id);

    let ids: Vec<&str> = app
        .recent_sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            seeded_ids[3].as_str(),
            seeded_ids[2].as_str(),
            seeded_ids[1].as_str(),
        ]
    );

    // Simulates `/clear`: clearing the active session ID and refreshing brings the previous session
    // to the top of the recent list.
    app.clear_session_id();
    app.refresh_recent_sessions();
    let refreshed_ids: Vec<&str> = app
        .recent_sessions()
        .iter()
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(
        refreshed_ids,
        vec![
            seeded_ids[4].as_str(),
            seeded_ids[3].as_str(),
            seeded_ids[2].as_str(),
        ]
    );
}

#[test]
fn welcome_screen_reflects_discovered_skill_count() {
    let dir = tempdir().expect("create tempdir");
    write_test_skill(
        dir.path(),
        "alpha",
        indoc! {"
            ---
            name: alpha
            description: Alpha skill
            ---
            Alpha instructions
        "},
    );
    write_test_skill(
        dir.path(),
        "beta",
        indoc! {"
            ---
            name: beta
            description: Beta skill
            ---
            Beta instructions
        "},
    );
    let registry = Arc::new(SkillRegistry::discover(&[dir.path().to_path_buf()]));
    let app = App::new(TEST_MODEL)
        .with_app_version("0.3.0")
        .with_skills(&registry);
    assert_eq!(app.skill_count(), 2);

    let rendered = render_to_string(&app, 100, 16);
    assert!(
        rendered.contains("0 plugins · 2 skills"),
        "rendered:\n{rendered}"
    );
}

#[tokio::test]
async fn welcome_screen_reflects_loaded_plugins() {
    let plugins = vec![
        mock_plugin("tools", Vec::new()).await,
        mock_plugin("statusline", Vec::new()).await,
    ];
    let app = App::new(TEST_MODEL)
        .with_app_version("0.3.0")
        .with_plugins(plugins);
    assert_eq!(app.plugin_count(), 2);

    let rendered = render_to_string(&app, 100, 16);
    assert!(
        rendered.contains("2 plugins · 0 skills"),
        "rendered:\n{rendered}"
    );
}

#[test]
fn welcome_screen_centers_wide_container_and_anchors_compact_top_left() {
    let app = welcome_app();

    let wide_buf = render_buffer(&app, 120, 24);
    let (wide_x, wide_y) = find_text(&wide_buf, "oxide-code v0.3.0");
    assert_eq!(
        wide_x, 20,
        "120-col viewport should center 80-col container"
    );
    assert!(
        wide_y > 0,
        "wide tall viewport should apply optical top pad"
    );

    let compact_buf = render_buffer(&app, 64, 12);
    let (compact_x, compact_y) = find_text(&compact_buf, "oxide-code v0.3.0");
    assert_eq!(compact_x, 1);
    assert_eq!(compact_y, 0);
}

#[test]
fn welcome_screen_handles_zero_and_tiny_viewports_without_panicking() {
    let app = welcome_app();
    for (w, h) in [(0, 0), (1, 1), (10, 4), (52, 4), (76, 10)] {
        _ = render_to_string(&app, w, h);
    }
}

#[test]
fn welcome_screen_renders_daemon_badge_only_in_daemon_mode() {
    let standalone = welcome_app().with_daemon_mode(false);
    let standalone_rendered = render_to_string(&standalone, 100, 18);
    assert!(
        !standalone_rendered.contains("daemon"),
        "standalone welcome banner must omit daemon badge:\n{standalone_rendered}"
    );

    let daemon_unicode = welcome_app().with_daemon_mode(true);
    let unicode_rendered = render_to_string(&daemon_unicode, 100, 18);
    assert!(
        unicode_rendered.contains("● daemon"),
        "daemon welcome banner must render Unicode daemon badge:\n{unicode_rendered}"
    );

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
        .expect("resolve ascii config");
    let daemon_ascii = welcome_app()
        .with_daemon_mode(true)
        .with_tui_config(ascii_cfg);
    let ascii_rendered = render_to_string(&daemon_ascii, 100, 18);
    assert!(
        ascii_rendered.contains("sandbox on | daemon"),
        "daemon welcome banner must render ASCII daemon badge:\n{ascii_rendered}"
    );
    assert!(
        !ascii_rendered.contains("● daemon"),
        "ASCII preset must not emit Unicode bullet:\n{ascii_rendered}"
    );
}

fn welcome_app() -> App {
    let mut app = App::new(TEST_MODEL)
        .with_app_version("0.3.0")
        .with_provider("google")
        .with_reasoning_effort(ReasoningEffort::Medium)
        .with_sandbox_enabled(true)
        .with_skills(&sample_skills(3))
        .with_recent_sessions(sample_recent_sessions());
    app.set_wall_clock_ms_override(Some(TEST_WALL_CLOCK_MS));
    app.set_plugin_count_override(Some(2));
    app
}

fn sample_skills(count: usize) -> Arc<SkillRegistry> {
    let mut registry = SkillRegistry::new();
    for idx in 0..count {
        _ = registry.register(Skill {
            name: format!("skill-{idx}"),
            description: format!("Skill {idx}"),
            path: PathBuf::from(format!(".agents/skills/skill-{idx}/SKILL.md")),
            activation: SkillActivation::OnDemand,
            user_invocable: true,
            on_files: Vec::new(),
            on_tools: Vec::new(),
            on_match: SkillMatchMode::Any,
        });
    }
    Arc::new(registry)
}

fn sample_recent_sessions() -> Vec<SessionRecord> {
    let now = TEST_WALL_CLOCK_MS;
    vec![
        SessionRecord {
            id: "s-1".to_owned(),
            title: "Fix plugin RPC timeout handling".to_owned(),
            model: TEST_MODEL.to_owned(),
            working_dir: "/repo/ox".to_owned(),
            parent_session_id: None,
            forked_from_seq: None,
            created_at: now - 30 * 60_000,
            updated_at: now - 12 * 60_000,
            archived_at: None,
            cost_micros: None,
        },
        SessionRecord {
            id: "s-2".to_owned(),
            title: "Unify overlay search and confirm UI".to_owned(),
            model: TEST_MODEL.to_owned(),
            working_dir: "/repo/ox".to_owned(),
            parent_session_id: None,
            forked_from_seq: None,
            created_at: now - 4 * 3_600_000,
            updated_at: now - 2 * 3_600_000,
            archived_at: None,
            cost_micros: None,
        },
        SessionRecord {
            id: "s-3".to_owned(),
            title: "Collapse multi-line thinking blocks".to_owned(),
            model: TEST_MODEL.to_owned(),
            working_dir: "/repo/ox".to_owned(),
            parent_session_id: None,
            forked_from_seq: None,
            created_at: now - 2 * 86_400_000,
            updated_at: now - 86_400_000,
            archived_at: None,
            cost_micros: None,
        },
    ]
}
