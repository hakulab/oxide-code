use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use insta::assert_snapshot;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::message::{AttachmentSource, ContentBlock, Message};
use ox_core::plugin::{
    PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskOutputStream,
};
use ox_core::session::ForkPoint;
use ox_core::test_support::{SessionSeed, TEST_MODEL};
use ox_protocol::display::{DisplayBlock, DisplayField, ToolDisplay};
use ratatui::layout::Position;
use unicode_width::UnicodeWidthStr as _;

use super::{
    assert_cell_style, buffer_text, ctrl, key, render_buffer, render_frame, render_snapshot,
    render_snapshot_matrix, render_to_string, row_text, test_app, test_app_with_sessions,
    type_text,
};
use crate::app::{
    App, EntryViewerSource, FullscreenMode, ResumeState, TaskId, ToolCallStatus, TranscriptEntry,
    entry_viewer_copy_text,
};
use crate::input::keymap::{CommandId, KeySequence, Keymap};
use crate::render::ui::entry_viewer::build_entry_viewer_lines;
use crate::style::config::{
    TuiConfig, TuiGlyphsConfig, load_builtin_tui_preset, resolve_tui_config,
};
use crate::style::theme::Theme;
use crate::test_support::{
    TEST_WALL_CLOCK_MS, enqueue_bash_permission, find_text, line_text, plugin_task_started,
};

#[test]
fn render_fullscreen_rewind_shows_transcript_and_footer() {
    let mut app = test_app().with_messages(vec![
        Message::user("first prompt"),
        Message::assistant("first answer"),
        Message::user("second prompt"),
        Message::assistant("second answer"),
    ]);

    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));

    let turn_2 = render_snapshot(&app, 104, 16);

    app.handle_key(key(KeyCode::Up));
    let turn_1 = render_snapshot(&app, 104, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("turn_2", turn_2),
        ("turn_1", turn_1),
    ]));

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg =
        resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new()).expect("resolve ascii");
    let mut ascii_app = test_app().with_tui_config(ascii_cfg).with_messages(vec![
        Message::user("first prompt"),
        Message::assistant("ok"),
    ]);
    type_text(&mut ascii_app, "/rewind");
    ascii_app.handle_key(key(KeyCode::Enter));
    let ascii_screen = render_to_string(&ascii_app, 110, 12);
    assert!(
        ascii_screen.contains("Up/Down turn | Shift+Up/Down scroll"),
        "expected ASCII rewind footer hints without Unicode arrows:\n{ascii_screen}"
    );
    assert!(
        !ascii_screen.contains('↑') && !ascii_screen.contains('↓'),
        "ASCII rewind footer must not leak Unicode arrows:\n{ascii_screen}"
    );
}

#[test]
fn render_fullscreen_resume_wide_split_and_narrow_layouts() {
    let (mut app, _store) = test_app_with_sessions([SessionSeed::new("session-1")
        .title("Refactor TUI")
        .working_dir("/work/ox")
        .messages([
            Message::user("preview hello"),
            Message::assistant("preview `reply`"),
        ])]);
    app = app.with_cwd("/work/ox").with_session_id("session-1");

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    let wide_split = render_snapshot(&app, 110, 16);

    let narrow_list = render_snapshot(&app, 80, 16);

    app.handle_key(ctrl('e'));
    let narrow_preview = render_snapshot(&app, 80, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("wide_split", wide_split),
        ("narrow_list", narrow_list),
        ("narrow_preview", narrow_preview),
    ]));
}

#[test]
fn render_fullscreen_resume_ascii_and_empty_preview_states() {
    let (mut app, fork_id) = open_ascii_resume_app();

    let wide = render_snapshot(&app, 110, 16).replace(&fork_id, "<fork-id>");

    type_text(&mut app, "s-empty");
    let empty_preview_wide = render_snapshot(&app, 110, 16);

    app.handle_key(ctrl('e'));
    let empty_preview_narrow = render_snapshot(&app, 80, 16);
    app.handle_key(ctrl('e'));

    type_text(&mut app, "zzz-no-match");
    let empty_filtered = render_snapshot(&app, 110, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("wide", wide),
        ("empty_preview_wide", empty_preview_wide),
        ("empty_preview_narrow", empty_preview_narrow),
        ("empty_filtered", empty_filtered),
    ]));
    assert_ne!(fork_id, "");
}

#[test]
fn render_fullscreen_resume_action_footers() {
    let (mut app, _fork_id) = open_ascii_resume_app();

    type_text(&mut app, "s-empty");

    app.handle_key(ctrl('r'));
    let rename_footer = render_snapshot(&app, 100, 16);
    app.handle_key(key(KeyCode::Esc));

    app.handle_key(ctrl('d'));
    let delete_footer = render_snapshot(&app, 100, 16);
    app.handle_key(key(KeyCode::Esc));

    app.handle_key(key(KeyCode::Esc));
    type_text(&mut app, "s-active");
    app.handle_key(ctrl('d'));
    let active_delete_notice = render_snapshot(&app, 100, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("rename_footer", rename_footer),
        ("delete_footer", delete_footer),
        ("active_delete_notice", active_delete_notice),
    ]));
}

#[test]
fn render_fullscreen_resume_updates_list_page_size_for_page_navigation() {
    let (mut app, _store) = test_app_with_sessions((1..=20).map(|idx| {
        SessionSeed::new(format!("s-{idx:02}"))
            .title(format!("Session {idx}"))
            .working_dir("/work/ox")
    }));
    app = app.with_cwd("/work/ox");

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    _ = render_to_string(&app, 100, 8);
    assert_eq!(resume_state(&app).list_page_size.get(), 1);

    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(resume_state(&app).selected, 1);

    _ = render_to_string(&app, 100, 20);
    assert_eq!(resume_state(&app).list_page_size.get(), 7);

    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(resume_state(&app).selected, 8);

    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(resume_state(&app).selected, 1);
}

#[test]
fn render_fullscreen_resume_aligns_search_query_with_session_rows_across_presets() {
    for (preset, expected_prefix) in [("default", "⌕  "), ("nerd", "\u{f002}  "), ("ascii", "? ")]
    {
        let preset_table = load_builtin_tui_preset(preset).expect("built-in preset");
        let mut cfg = resolve_tui_config(None, Some(&preset_table), &toml::Table::new())
            .expect("resolve built-in preset");
        cfg.layout.panes.sessions = crate::app::DockSlot::Bottom;
        let (mut app, _store) = test_app_with_sessions([
            SessionSeed::new("s-first")
                .title("First Session")
                .working_dir("/work/ox"),
            SessionSeed::new("s-second")
                .title("Second Session")
                .working_dir("/work/ox"),
        ]);
        app = app.with_cwd("/work/ox").with_tui_config(cfg);

        type_text(&mut app, "/resume");
        app.handle_key(key(KeyCode::Enter));

        let buf = render_buffer(&app, 110, 14);
        let search_row = row_text(&buf, 1);
        assert!(
            search_row.contains(&format!("{expected_prefix}Search sessions")),
            "{preset}: expected {expected_prefix:?} before placeholder in `{search_row}`"
        );
        let title_row = row_text(&buf, 3);
        let meta_row = row_text(&buf, 4);

        let query_col = search_row[..search_row.find("Search sessions").expect("search")].width();
        let title_col = title_row[..title_row
            .find("First Session")
            .or_else(|| title_row.find("Second Session"))
            .expect("session title")]
            .width();
        let meta_col = meta_row[..meta_row.find("now").expect("session metadata")].width();

        assert_eq!(
            query_col, title_col,
            "{preset}: search query col ({query_col}) should match session title col ({title_col})\n{search_row}\n{title_row}"
        );
        assert_eq!(
            query_col, meta_col,
            "{preset}: search query col ({query_col}) should match metadata col ({meta_col})\n{search_row}\n{meta_row}"
        );
    }
}

#[test]
fn render_fullscreen_resume_omits_dividers_on_short_terminals() {
    let (mut app, _store) = test_app_with_sessions([SessionSeed::new("s-short")
        .title("Short Viewport")
        .working_dir("/work/ox")]);
    app = app.with_cwd("/work/ox");

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    for height in 1..=6 {
        let rendered = render_to_string(&app, 110, height);
        assert!(
            !rendered.contains('┬') && !rendered.contains('┴'),
            "height={height}: expected internal dividers omitted:\n{rendered}"
        );
    }

    assert_snapshot!(render_snapshot(&app, 110, 5));
}

#[test]
fn render_fullscreen_resume_collapsible_tree_and_compacted_epochs() {
    let (mut app, store) = test_app_with_sessions([SessionSeed::new("s-root")
        .title("Auth Refactor")
        .working_dir("/work/ox")
        .messages([
            Message::user("early auth prompt"),
            Message::assistant("early auth reply"),
            Message::user("active prompt"),
            Message::assistant("active reply"),
        ])]);
    {
        let guard = store.lock().unwrap();
        guard
            .record_compaction("s-root", 1, "Compacted early auth", "manual")
            .unwrap();
        guard
            .create_child_session(
                "s-branch",
                "OAuth Side Chat",
                TEST_MODEL,
                "/work/ox",
                "s-root",
            )
            .unwrap();
        guard.set_updated_at("s-root", TEST_WALL_CLOCK_MS).unwrap();
        guard
            .set_updated_at("s-branch", TEST_WALL_CLOCK_MS)
            .unwrap();
    }
    app = app.with_cwd("/work/ox").with_session_id("s-root");

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    let collapsed = render_snapshot(&app, 110, 14);

    app.handle_key(key(KeyCode::Right));
    let expanded = render_snapshot(&app, 110, 14);

    app.handle_key(key(KeyCode::Right));
    let epoch_selected = render_snapshot(&app, 110, 14);

    assert_snapshot!(render_snapshot_matrix([
        ("collapsed", collapsed),
        ("expanded", expanded),
        ("epoch_selected", epoch_selected),
    ]));
}

#[test]
fn render_fullscreen_resume_dir_labels_basename_disambiguation_and_single_dir_omission() {
    let (mut single_app, _single_store) = test_app_with_sessions([
        SessionSeed::new("s-one")
            .title("First")
            .working_dir("/home/u/src/alpha")
            .message(Message::user("hi")),
        SessionSeed::new("s-two")
            .title("Second")
            .working_dir("/home/u/src/alpha"),
    ]);
    single_app = single_app.with_cwd("/home/u/src/alpha");
    type_text(&mut single_app, "/resume");
    single_app.handle_key(key(KeyCode::Enter));

    let single_screen = render_to_string(&single_app, 110, 14);
    assert!(
        single_screen.contains("now · 1 msg") && single_screen.contains("now · 0 msgs"),
        "single-directory list should omit dir label and model:\n{single_screen}"
    );
    assert!(
        !single_screen.contains("alpha") && !single_screen.contains(TEST_MODEL),
        "single-directory list should not show directory name or model:\n{single_screen}"
    );

    let (mut multi_app, _multi_store) = test_app_with_sessions([
        SessionSeed::new("s-a")
            .title("Alpha One")
            .working_dir("/home/u/team-a/app")
            .message(Message::user("a")),
        SessionSeed::new("s-b")
            .title("Alpha Two")
            .working_dir("/home/u/team-b/app")
            .message(Message::user("b")),
        SessionSeed::new("s-c")
            .title("Unique Repo")
            .working_dir("/home/u/projects/docs")
            .message(Message::user("c")),
    ]);
    multi_app = multi_app.with_cwd("/home/u/team-a/app");
    type_text(&mut multi_app, "/resume");
    multi_app.handle_key(key(KeyCode::Enter));
    multi_app.handle_key(key(KeyCode::Tab));

    let multi_screen = render_to_string(&multi_app, 110, 16);
    assert!(
        multi_screen.contains("now · team-a/app · 1 msg"),
        "colliding basename should disambiguate with parent component:\n{multi_screen}"
    );
    assert!(
        multi_screen.contains("now · team-b/app · 1 msg"),
        "second colliding basename should disambiguate with parent component:\n{multi_screen}"
    );
    assert!(
        multi_screen.contains("now · docs · 1 msg"),
        "non-colliding directory should show bare basename:\n{multi_screen}"
    );
    assert!(
        !multi_screen.contains(TEST_MODEL),
        "metadata row should omit model id:\n{multi_screen}"
    );
}

#[test]
fn render_fullscreen_resume_semantic_title_badges_and_full_row_selection() {
    let dir = "/home/u/src/app";
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-idle")
            .title("Idle Row")
            .working_dir(dir)
            .message(Message::user("hi")),
        SessionSeed::new("s-waiting")
            .title("Waiting Row")
            .working_dir(dir)
            .message(Message::user("hi")),
        SessionSeed::new("s-running")
            .title("Running Row")
            .working_dir(dir)
            .message(Message::user("hi")),
        SessionSeed::new("s-selected")
            .title("Selected Row")
            .working_dir(dir)
            .message(Message::user("hi")),
    ]);
    {
        let guard = store.lock().unwrap();
        for (idx, id) in ["s-selected", "s-running", "s-waiting", "s-idle"]
            .iter()
            .enumerate()
        {
            let offset = i64::try_from(idx).unwrap() * 60_000;
            guard
                .set_updated_at(id, TEST_WALL_CLOCK_MS - offset)
                .unwrap();
        }
    }
    let mut cfg = TuiConfig::default();
    cfg.layout.panes.sessions = crate::app::DockSlot::Bottom;
    app = app
        .with_tui_config(cfg)
        .with_cwd(dir)
        .with_session_id("s-selected");
    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));
    app.merge_daemon_sessions(vec![
        live_daemon_session("s-running", dir, "Running Row", "running", 1),
        live_daemon_session("s-waiting", dir, "Waiting Row", "waiting_permission", 1),
        live_daemon_session("s-idle", dir, "Idle Row", "idle", 0),
    ]);

    let buf = render_buffer(&app, 110, 16);
    let theme = app.theme().clone();

    let selected_row_text = row_text(&buf, 3);
    assert!(
        selected_row_text.contains("Selected Row [current]"),
        "expected selected session title and [current] badge on row 3:\n{selected_row_text}"
    );
    for col in 2..48 {
        assert_cell_style(
            &buf[(col, 3)],
            theme.overlay.selected,
            "resume",
            "selected row",
        );
    }
    assert_ne!(
        Some(buf[(49, 3)].bg),
        theme.overlay.selected.bg,
        "gutter cell before vertical divider should not be highlighted"
    );

    assert_cell_style(
        &buf[(2, 1)],
        theme.chrome.border_focused,
        "resume",
        "search icon",
    );

    let bold_item = theme
        .overlay
        .item
        .add_modifier(ratatui::style::Modifier::BOLD);
    let bold_running = theme
        .tool
        .running
        .add_modifier(ratatui::style::Modifier::BOLD);
    for (needle, expected, label) in [
        ("Running Row", bold_item, "unselected title"),
        ("running", theme.tool.running, "running badge"),
        ("permission", bold_running, "waiting badge"),
        ("live", theme.tool.ok, "live badge"),
    ] {
        let (col, row) = find_text(&buf, needle);
        assert_cell_style(&buf[(col, row)], expected, "resume", label);
    }

    type_text(&mut app, "Row");
    let query_buf = render_buffer(&app, 110, 16);
    let (query_col, query_row) = find_text(&query_buf, "Row");
    assert_cell_style(
        &query_buf[(query_col, query_row)],
        theme.overlay.item,
        "resume",
        "non-empty search query",
    );
}

#[test]
fn render_fullscreen_task_preview_running_header_uses_running_style() {
    let mut app = test_app();
    app.apply_plugin_task_event(plugin_task_started(
        "plug-a",
        "job-1",
        "build",
        "Build Job",
        None,
    ));
    assert!(app.open_task_preview(0));

    let buf = render_buffer(&app, 100, 12);
    let (col, row) = find_text(&buf, "Build Job");
    assert_cell_style(
        &buf[(col, row)],
        app.theme().tool.running,
        "task_preview",
        "running header",
    );
}

fn live_daemon_session(
    id: &str,
    dir: &str,
    title: &str,
    state: &str,
    attached_clients: usize,
) -> ox_daemon::DaemonSessionInfo {
    ox_daemon::DaemonSessionInfo {
        session_id: id.to_owned(),
        cwd: dir.to_owned(),
        title: Some(title.to_owned()),
        model: TEST_MODEL.to_owned(),
        mode: "auto".to_owned(),
        state: state.to_owned(),
        attached_clients,
        latest_seq: 2,
        created_at: None,
        updated_at: None,
    }
}

fn open_ascii_resume_app() -> (App, String) {
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-empty")
            .title("Empty Session")
            .working_dir("/a/b/c/ox"),
        SessionSeed::new("s-active")
            .title("")
            .working_dir("/a/b/c/ox")
            .message(Message::user("only one")),
    ]);
    let fork_id = {
        let guard = store.lock().unwrap();
        let fork_id = guard
            .fork_session("s-active", ForkPoint::Head, None)
            .unwrap()
            .id;
        guard.set_updated_at(&fork_id, TEST_WALL_CLOCK_MS).unwrap();
        fork_id
    };

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
        .expect("resolve ascii preset");

    app = app
        .with_tui_config(ascii_cfg)
        .with_cwd("/a/b/c/ox")
        .with_session_id("s-active");

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));
    (app, fork_id)
}

fn resume_state(app: &App) -> &ResumeState {
    app.resume().expect("expected open resume picker")
}

#[test]
fn focused_subagent_session_snapshot() {
    let mut app = test_app();
    app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
        ox_core::subagent::TeammateSnapshot {
            name: "reviewer".into(),
            description: "Check diff for race conditions".into(),
            profile: Some("explorer".into()),
            model: "Test Display Model".into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: ox_core::subagent::SpawnLifecycle::Persistent,
            state: ox_core::subagent::TeammateState::Running,
            turns: 2,
            session_id: None,
        },
    ));
    app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
        ox_core::subagent::TeammateSnapshot {
            name: "tester".into(),
            description: "Run test suite".into(),
            profile: None,
            model: ox_core::test_support::TEST_MODEL.into(),
            reasoning_effort: None,
            context_window: None,
            usage: ox_core::client::Usage::default(),
            lifecycle: ox_core::subagent::SpawnLifecycle::OneShot,
            state: ox_core::subagent::TeammateState::Completed,
            turns: 1,
            session_id: None,
        },
    ));
    app.apply_team_event(ox_core::subagent::TeamEvent::AgentEvent {
        name: "reviewer".into(),
        event: ox_core::agent::AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "src/lib.rs"}),
            summary: Some("src/lib.rs".into()),
        },
    });
    app.apply_team_event(ox_core::subagent::TeamEvent::AgentEvent {
        name: "reviewer".into(),
        event: ox_core::agent::AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "fn main() {}\n".into(),
            is_error: false,
            display: None,
        },
    });
    app.apply_team_event(ox_core::subagent::TeamEvent::AgentEvent {
        name: "reviewer".into(),
        event: ox_core::agent::AgentEvent::TextDelta("Found no race conditions.".into()),
    });

    let strip_frame = render_snapshot(&app, 80, 12);

    assert!(app.focus_subagent("reviewer"));
    let focused_frame = render_snapshot(&app, 80, 14);

    type_text(&mut app, "Also check error paths");
    let draft_frame = render_snapshot(&app, 80, 14);

    assert_snapshot!(render_snapshot_matrix([
        ("strip_with_model", strip_frame),
        ("focused_subagent", focused_frame),
        ("subagent_draft", draft_frame),
    ]));
}

#[test]
fn plugin_task_preview_renders_empty_states_notices_and_ascii() {
    let mut app = test_app();
    app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-running",
        "shell",
        "running-empty",
        None,
    ));
    app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-done",
        "shell",
        "done-empty",
        None,
    ));
    app.apply_plugin_task_event(PluginTaskEvent::Finished {
        plugin_name: "tools".into(),
        params: TaskFinishedParams {
            task_id: "job-done".into(),
            state: TaskFinalState::Completed,
            exit_code: Some(0),
            summary: None,
            session_id: None,
        },
    });
    app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-failed",
        "shell",
        "failed-empty",
        None,
    ));
    app.apply_plugin_task_event(PluginTaskEvent::Finished {
        plugin_name: "tools".into(),
        params: TaskFinishedParams {
            task_id: "job-failed".into(),
            state: TaskFinalState::Failed,
            exit_code: Some(1),
            summary: Some("timeout".into()),
            session_id: None,
        },
    });
    app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-cancelled",
        "shell",
        "cancelled-empty",
        None,
    ));
    app.apply_plugin_task_event(PluginTaskEvent::Finished {
        plugin_name: "tools".into(),
        params: TaskFinishedParams {
            task_id: "job-cancelled".into(),
            state: TaskFinalState::Cancelled,
            exit_code: None,
            summary: None,
            session_id: None,
        },
    });

    assert!(app.open_task_preview(0));
    let running_frame = render_to_string(&app, 80, 10);
    assert!(running_frame.contains("Waiting for output..."));

    app.set_task_preview_notice(
        crate::notices::NoticeSeverity::Info,
        "Cancelled running-empty",
    );
    let notice_frame = render_to_string(&app, 80, 10);
    assert!(notice_frame.contains("Cancelled running-empty"));

    for (expected, expect_empty_placeholder) in [
        ("cancelled", true),
        ("failed: timeout", false),
        ("completed", true),
    ] {
        app.handle_key(key(KeyCode::Right));
        let frame = render_to_string(&app, 80, 10);
        assert!(
            frame.contains(expected),
            "missing `{expected}` in:\n{frame}"
        );
        if expect_empty_placeholder {
            assert!(frame.contains("No output captured."));
        }
    }

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
        .expect("resolve ascii preset");
    app = app.with_tui_config(ascii_cfg);
    let ascii_frame = render_to_string(&app, 80, 10);
    assert!(ascii_frame.contains("Left/Right switch"));
}

#[test]
fn task_preview_sanitizes_untrusted_metadata_fields() {
    let mut app = test_app();
    app.apply_plugin_task_event(crate::test_support::plugin_task_started(
        "demo",
        "t-1",
        "build\x1b[31m-kind\x1b[0m",
        "task\x1b]0;pwn\x07-name",
        Some("desc\x1b[32m\tclean\x1b[0m\x07"),
    ));
    app.apply_plugin_task_event(ox_core::plugin::PluginTaskEvent::Finished {
        plugin_name: "demo".into(),
        params: ox_core::plugin::TaskFinishedParams {
            task_id: "t-1".into(),
            state: ox_core::plugin::TaskFinalState::Failed,
            exit_code: Some(1),
            summary: Some("step\x1bP+q\x1b\\-1".into()),
            session_id: None,
        },
    });

    assert!(app.open_task_preview(0));
    let frame = render_to_string(&app, 100, 10);
    assert!(
        !frame.chars().any(|c| c.is_control() && c != '\n'),
        "task preview must not emit control chars:\n{frame}"
    );
    assert!(frame.contains("task-name"), "sanitized name:\n{frame}");
    assert!(frame.contains("build-kind"), "sanitized kind:\n{frame}");
    assert!(
        frame.contains("failed: step-1"),
        "sanitized state:\n{frame}"
    );
    assert!(
        frame.contains("desc    clean"),
        "sanitized description:\n{frame}"
    );
}

#[test]
fn resume_picker_and_fullscreen_notice_sanitize_untrusted_fields() {
    let (mut app, store) = test_app_with_sessions([
        SessionSeed::new("s-other")
            .title("Other Repo")
            .working_dir("/a/b/other"),
        SessionSeed::new("s-dirty")
            .title("Title\x1b[31m\tClean\x1b[0m")
            .working_dir("/a/b/\x1b]0;https://example.com/x\x07proj\tdir")
            .messages([
                Message::user("epoch\x1b[32m\tuser\x1b[0m"),
                Message::assistant("reply"),
                Message::user("active"),
                Message::assistant("active reply"),
            ]),
    ]);
    {
        let guard = store.lock().unwrap();
        guard
            .record_compaction("s-dirty", 1, "sum\x1b]0;osc\x07\tpreview", "manual")
            .unwrap();
        guard.set_updated_at("s-dirty", TEST_WALL_CLOCK_MS).unwrap();
        guard
            .set_updated_at("s-other", TEST_WALL_CLOCK_MS - 60_000)
            .unwrap();
    }
    let mut cfg = TuiConfig::default();
    cfg.layout.panes.sessions = crate::app::DockSlot::Bottom;
    app = app
        .with_tui_config(cfg)
        .with_cwd("/a/b/proj")
        .with_session_id("s-dirty");

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Tab));
    let session_frame = render_to_string(&app, 160, 16);
    assert!(
        !session_frame.chars().any(|c| c.is_control() && c != '\n'),
        "resume picker session view must not emit control chars:\n{session_frame}"
    );
    assert!(
        session_frame.contains("Title    Clean"),
        "sanitized session title expected in:\n{session_frame}"
    );
    assert!(
        session_frame.contains("proj    dir"),
        "sanitized working_dir expected in:\n{session_frame}"
    );

    app.handle_key(key(KeyCode::Right));
    if let Some(state) = app.resume_mut()
        && let Some(epochs) = state.cached_epochs.get_mut("s-dirty")
        && let Some(epoch) = epochs.first_mut()
    {
        epoch.first_user_preview = Some("epoch\x1b[32m\tuser\x1b[0m".into());
        epoch.summary_preview = Some("sum\x1b]0;osc\x07\tpreview".into());
    }
    app.handle_key(key(KeyCode::Right));
    let epoch_frame = render_to_string(&app, 120, 16);
    assert!(
        !epoch_frame.chars().any(|c| c.is_control() && c != '\n'),
        "resume picker epoch view must not emit control chars:\n{epoch_frame}"
    );
    assert!(
        epoch_frame.contains("epoch    user"),
        "sanitized epoch preview expected in:\n{epoch_frame}"
    );
    assert!(
        epoch_frame.contains("Summary: sum    preview"),
        "sanitized epoch summary header expected in:\n{epoch_frame}"
    );

    app.handle_key(key(KeyCode::Esc));
    app.apply_plugin_task_event(crate::test_support::plugin_task_started(
        "demo", "t-1", "build", "task", None,
    ));
    assert!(app.open_task_preview(0));
    app.set_task_preview_notice(
        crate::notices::NoticeSeverity::Info,
        "notice\x1b[31m\tmsg\x1b[0m\x07",
    );
    let notice_frame = render_to_string(&app, 100, 10);
    assert!(
        !notice_frame.chars().any(|c| c.is_control() && c != '\n'),
        "fullscreen notice footer must not emit control chars:\n{notice_frame}"
    );
    assert!(
        notice_frame.contains("notice    msg"),
        "sanitized fullscreen notice expected in:\n{notice_frame}"
    );
}

#[test]
fn resume_places_cursor_on_search_bar_and_rename_footer() {
    let (mut app, _store) = test_app_with_sessions([SessionSeed::new("s-cursor")
        .title("Alpha Session")
        .working_dir("/work/ox")]);
    let mut cfg = TuiConfig::default();
    cfg.layout.panes.sessions = crate::app::DockSlot::Bottom;
    app = app.with_tui_config(cfg).with_cwd("/work/ox");

    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));

    let (buf, empty_cursor) = render_frame(&app, 100, 14);
    let search_row = row_text(&buf, 1);
    let query_start_x = u16::try_from(
        search_row[..search_row
            .find("Search sessions")
            .expect("search placeholder")]
            .width(),
    )
    .expect("x fits in u16");
    assert_eq!(
        empty_cursor,
        Position::new(query_start_x, 1),
        "/resume should place cursor at start of search bar when query is empty"
    );

    type_text(&mut app, "Alp");
    let (_, typed_cursor) = render_frame(&app, 100, 14);
    assert_eq!(
        typed_cursor,
        Position::new(query_start_x + 3, 1),
        "/resume should advance search cursor as query is typed"
    );

    app.handle_key(key(KeyCode::Backspace));
    let (_, moved_cursor) = render_frame(&app, 100, 14);
    assert_eq!(
        moved_cursor,
        Position::new(query_start_x + 2, 1),
        "/resume search cursor should retreat on Backspace"
    );

    // Overflowing query scrolls horizontally and keeps cursor strictly left of badges/count.
    type_text(&mut app, "abcdefghijklmnopqrstuvwxyz0123456789");
    let (overflow_buf, overflow_cursor) = render_frame(&app, 60, 14);
    let overflow_row = row_text(&overflow_buf, 1);
    let count_x =
        u16::try_from(overflow_row[..overflow_row.find(" (").expect("count suffix")].width())
            .expect("count x fits in u16");
    assert!(
        overflow_row.contains("789") && overflow_cursor.x < count_x,
        "/resume overflowing query must show tail and keep cursor left of count: row={overflow_row:?}, cursor={overflow_cursor:?}, count_x={count_x}"
    );

    // Clear query so the session row is visible again before testing rename mode.
    app.handle_key(ctrl('u'));

    // Entering rename mode moves cursor to the inline rename footer inside the dock frame.
    app.handle_key(ctrl('r'));
    let (rename_buf, rename_cursor) = render_frame(&app, 100, 14);
    let (_, footer_y) = find_text(&rename_buf, "Rename: Alpha Session_");
    let footer_row = row_text(&rename_buf, footer_y);
    let expected_rename_x =
        u16::try_from(footer_row[..footer_row.find('_').expect("rename cursor marker")].width())
            .expect("x fits in u16");
    assert_eq!(
        rename_cursor,
        Position::new(expected_rename_x, footer_y),
        "/resume rename mode should place terminal cursor on the rename footer"
    );
}

#[test]
fn entry_viewer_renders_full_shell_and_tool_call_with_scroll_and_copy() {
    let shell_250: String = (1..=250)
        .map(|i| format!("shell-line-{i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    let tool_250: String = (1..=250)
        .map(|i| format!("tool-line-{i:03}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut app = test_app();
    app.record_shell_result("seq 250".into(), shell_250.clone(), Some(0), true);
    app.apply_agent_event(ox_core::agent::AgentEvent::ToolCallStart {
        id: "c_big".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "big.log"}),
        summary: Some("big.log".into()),
    });
    app.apply_agent_event(ox_core::agent::AgentEvent::ToolResult {
        call_id: "c_big".into(),
        name: "read".into(),
        content: tool_250,
        is_error: false,
        display: None,
    });

    assert!(app.open_entry_viewer(crate::app::EntryViewerSource::Transcript, 0));
    let top_view = render_to_string(&app, 80, 14);
    assert!(top_view.contains("!seq 250 (exit 0)") && top_view.contains("250 lines"));
    assert!(top_view.contains("shell-line-001") && top_view.contains("1-10/250"));
    assert!(
        top_view.contains("↑/↓ scroll") && top_view.contains("Home/End top/end"),
        "expected arrow and Home/End hints in entry viewer footer:\n{top_view}"
    );
    assert!(
        !top_view.contains("j/k scroll") && !top_view.contains("g/G top/end"),
        "entry viewer footer should advertise arrow/Home/End ahead of Vim keys:\n{top_view}"
    );

    app.handle_key(key('j'));
    app.handle_key(key(KeyCode::Down));
    let scrolled_down = render_to_string(&app, 80, 14);
    assert!(
        !scrolled_down.contains("shell-line-001")
            && scrolled_down.contains("shell-line-003")
            && scrolled_down.contains("3-12/250"),
        "expected viewport shifted by 2 rows:\n{scrolled_down}"
    );

    app.handle_key(key('k'));
    app.handle_key(key(KeyCode::Up));
    let scrolled_back = render_to_string(&app, 80, 14);
    assert!(scrolled_back.contains("shell-line-001") && scrolled_back.contains("1-10/250"));

    app.handle_key(key(KeyCode::PageDown));
    let paged_down = render_to_string(&app, 80, 14);
    assert!(
        !paged_down.contains("shell-line-001")
            && paged_down.contains("shell-line-009")
            && paged_down.contains("9-18/250"),
        "expected PageDown viewport shift:\n{paged_down}"
    );
    app.handle_key(key(KeyCode::PageUp));
    let paged_up = render_to_string(&app, 80, 14);
    assert!(paged_up.contains("shell-line-001") && paged_up.contains("1-10/250"));

    app.handle_key(key('G'));
    let bottom_view = render_to_string(&app, 80, 14);
    assert!(bottom_view.contains("shell-line-250") && bottom_view.contains("241-250/250"));

    app.handle_key(key('g'));
    assert!(render_to_string(&app, 80, 14).contains("shell-line-001"));

    assert_eq!(
        app.handle_key(key('c')),
        Some(crate::app::AppAction::CopyToClipboard(shell_250.clone()))
    );
    assert_eq!(
        app.handle_key(key('y')),
        Some(crate::app::AppAction::CopyToClipboard(shell_250))
    );
    app.set_fullscreen_notice(
        crate::notices::NoticeSeverity::Info,
        "Copied to clipboard",
        std::time::Duration::from_secs(2),
    );
    assert!(render_to_string(&app, 80, 14).contains("Copied to clipboard"));

    app.handle_key(key('q'));
    assert!(app.fullscreen().is_none());

    assert!(app.open_entry_viewer(crate::app::EntryViewerSource::Transcript, 1));
    let tool_top = render_to_string(&app, 80, 14);
    assert!(tool_top.contains("read") && tool_top.contains("big.log"));
    assert!(tool_top.contains("tool-line-001"));
    app.handle_key(key(KeyCode::End));
    assert!(render_to_string(&app, 80, 14).contains("tool-line-250"));
    app.handle_key(ctrl('c'));
    assert!(app.fullscreen().is_none());
}

#[test]
fn entry_viewer_caps_past_max_lines_and_preemption_restores_rewind_expand() {
    let over_cap_count = crate::render::ui::disclosure::ENTRY_VIEWER_MAX_LINES + 20;
    let huge_shell: String = (1..=over_cap_count)
        .map(|i| format!("cap-row-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut cap_app = test_app();
    cap_app.record_shell_result("seq huge".into(), huge_shell.clone(), Some(0), true);
    assert!(cap_app.open_entry_viewer(crate::app::EntryViewerSource::Transcript, 0));
    _ = render_to_string(&cap_app, 90, 14);
    cap_app.handle_key(key('G'));
    let cap_bottom = render_to_string(&cap_app, 90, 14);
    assert!(
        cap_bottom.contains("… +20 more lines (press c to copy full content)"),
        "expected cap notice at bottom:\n{cap_bottom}"
    );
    assert_eq!(
        cap_app.handle_key(key('c')),
        Some(crate::app::AppAction::CopyToClipboard(huge_shell))
    );

    let mut rewind_app = test_app().with_messages(vec![
        Message::user("turn 1"),
        Message::assistant("answer 1"),
    ]);
    rewind_app.record_shell_result("seq 25".into(), "row\n".repeat(25), Some(0), true);
    assert!(!rewind_app.expanded());
    type_text(&mut rewind_app, "/rewind");
    rewind_app.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        rewind_app.fullscreen(),
        Some(FullscreenMode::Rewind(_))
    ));
    rewind_app.handle_key(ctrl('o'));
    match rewind_app.fullscreen() {
        Some(FullscreenMode::Rewind(rewind_state)) => {
            assert!(rewind_state.expand.default_expanded());
        }
        other => panic!("expected Rewind fullscreen mode, got {other:?}"),
    }
    assert!(!rewind_app.expanded());
    assert!(rewind_app.open_entry_viewer(crate::app::EntryViewerSource::Rewind, 2));
    assert!(matches!(
        rewind_app.fullscreen(),
        Some(FullscreenMode::EntryViewer(_))
    ));

    let (tx, _rx) = tokio::sync::oneshot::channel();
    rewind_app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "bash",
        serde_json::json!({"command": "echo hi"}),
        None,
        tx,
    ));
    assert!(rewind_app.fullscreen().is_none());
    assert!(
        !rewind_app.expanded(),
        "permission preemption of EntryViewer wrapping Rewind must preserve main expand state"
    );
    assert!(rewind_app.active_permission_prompt().is_some());
}

#[test]
fn entry_viewer_copy_text_covers_entry_variants() {
    let display_fields = ToolDisplay {
        summary: Some("meta".into()),
        preview: None,
        blocks: vec![DisplayBlock::Fields {
            title: Some("Details".into()),
            fields: vec![
                DisplayField {
                    key: "host".into(),
                    value: "localhost".into(),
                },
                DisplayField {
                    key: "port".into(),
                    value: "8080".into(),
                },
            ],
        }],
    };
    let copy_cases: Vec<(&str, TranscriptEntry, Option<&str>)> = vec![
        (
            "tool ok text wins",
            TranscriptEntry::ToolCall {
                id: "1".into(),
                name: "read".into(),
                arguments: r#"{"path":"a"}"#.into(),
                summary: None,
                status: ToolCallStatus::Ok("body-ok".into()),
                display: Some(display_fields.clone()),
                started_at: None,
                duration: None,
            },
            Some("body-ok"),
        ),
        (
            "tool display blocks fallback when status empty",
            TranscriptEntry::ToolCall {
                id: "2".into(),
                name: "inspect".into(),
                arguments: r#"{"id":1}"#.into(),
                summary: None,
                status: ToolCallStatus::Ok(String::new()),
                display: Some(display_fields),
                started_at: None,
                duration: None,
            },
            Some("host: localhost\nport: 8080"),
        ),
        (
            "tool arguments fallback when running without display",
            TranscriptEntry::ToolCall {
                id: "3".into(),
                name: "bash".into(),
                arguments: r#"{"cmd":"ls"}"#.into(),
                summary: None,
                status: ToolCallStatus::Running(None),
                display: None,
                started_at: None,
                duration: None,
            },
            Some(r#"{"cmd":"ls"}"#),
        ),
        (
            "thinking trims trailing whitespace",
            TranscriptEntry::Thinking("step 1\nstep 2\n\n".into()),
            Some("step 1\nstep 2"),
        ),
        (
            "shell falls back to command when output empty",
            TranscriptEntry::Shell {
                command: "true".into(),
                output: String::new(),
                exit_code: Some(0),
                injected: false,
            },
            Some("true"),
        ),
        (
            "compaction summary trims",
            TranscriptEntry::CompactionSummary {
                summary: "  kept summary  ".into(),
                archived_session_id: Some("session-1".into()),
                archived_seq_range: Some((1, 5)),
            },
            Some("kept summary"),
        ),
    ];

    for (label, entry, expected) in copy_cases {
        assert_eq!(
            entry_viewer_copy_text(&entry).as_deref(),
            expected,
            "copy case: {label}"
        );
    }
}

#[test]
fn entry_viewer_renders_thinking_compaction_json_and_running_variants() {
    let theme = Theme::default();
    let glyphs = TuiGlyphsConfig::default();
    let render_joined = |entry: &TranscriptEntry| -> String {
        build_entry_viewer_lines(entry, 80, &theme, &glyphs)
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n")
    };

    let thinking_text = render_joined(&TranscriptEntry::Thinking("line a\nline b".into()));
    assert!(thinking_text.contains("line a") && thinking_text.contains("line b"));

    let compact_text = render_joined(&TranscriptEntry::CompactionSummary {
        summary: "## Decisions\n- kept item".into(),
        archived_session_id: Some("session-42".into()),
        archived_seq_range: Some((1, 10)),
    });
    assert!(
        compact_text.contains("Decisions") && compact_text.contains("ox sessions show session-42"),
        "expected compaction summary and archive pointer:\n{compact_text}"
    );

    let json_tool = render_joined(&TranscriptEntry::ToolCall {
        id: "j1".into(),
        name: "api".into(),
        arguments: "{}".into(),
        summary: None,
        status: ToolCallStatus::Ok(r#"{"alpha":1,"beta":2}"#.into()),
        display: None,
        started_at: None,
        duration: None,
    });
    assert!(json_tool.contains(r#""alpha""#) && json_tool.contains(r#""beta""#));

    let running_tool = render_joined(&TranscriptEntry::ToolCall {
        id: "r1".into(),
        name: "wait".into(),
        arguments: "{}".into(),
        summary: None,
        status: ToolCallStatus::Running(None),
        display: None,
        started_at: None,
        duration: None,
    });
    assert!(running_tool.contains("Running..."));
}

#[test]
fn entry_viewer_lifecycle_guards_reject_invalid_sources_and_permissions() {
    let mut app = test_app().with_messages(vec![
        Message::user("turn 1"),
        Message::assistant("answer 1"),
    ]);
    assert!(
        !app.open_entry_viewer(EntryViewerSource::Rewind, 0),
        "Rewind source must be rejected when not in Rewind fullscreen"
    );

    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));
    assert!(
        app.fullscreen()
            .is_some_and(FullscreenMode::is_rewind_active)
    );
    assert!(app.open_entry_viewer(EntryViewerSource::Rewind, 0));
    assert!(
        app.fullscreen()
            .is_some_and(FullscreenMode::is_rewind_active),
        "EntryViewer wrapping Rewind must report is_rewind_active()"
    );
    app.close_entry_viewer();
    app.handle_key(key(KeyCode::Esc));
    assert!(app.fullscreen().is_none());

    let _perm_rx = enqueue_bash_permission(&mut app, "echo blocked");
    assert!(
        !app.open_entry_viewer(EntryViewerSource::Transcript, 0),
        "open_entry_viewer must be blocked while a permission prompt is active"
    );
}

#[test]
fn entry_viewer_task_preview_eviction_opens_and_resyncs_on_close() {
    let mut tp_app = test_app();
    tp_app.apply_plugin_task_event(plugin_task_started(
        "tools", "job-ev", "shell", "job-ev", None,
    ));
    let lines_25: String = (1..=25)
        .map(|i| format!("evicted-tool-row-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    tp_app.apply_plugin_task_event(PluginTaskEvent::Output {
        plugin_name: "tools".into(),
        params: TaskOutputParams {
            task_id: "job-ev".into(),
            stream: TaskOutputStream::Stdout,
            chunk: lines_25,
            session_id: None,
        },
    });
    assert!(tp_app.open_task_preview(0));

    let tp_buf = render_buffer(&tp_app, 90, 28);
    let (col, row) = find_text(&tp_buf, "[Show all 25 lines]");
    assert_eq!(
        tp_app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert_eq!(
        tp_app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert!(matches!(
        tp_app.fullscreen(),
        Some(FullscreenMode::EntryViewer(state)) if state.source == EntryViewerSource::TaskPreview
    ));
    assert!(render_to_string(&tp_app, 90, 14).contains("evicted-tool-row-01"));

    tp_app.apply_plugin_task_event(PluginTaskEvent::Finished {
        plugin_name: "tools".into(),
        params: TaskFinishedParams {
            task_id: "job-ev".into(),
            state: TaskFinalState::Completed,
            exit_code: Some(0),
            summary: None,
            session_id: None,
        },
    });
    for idx in 0..7 {
        let task_id = format!("finished-{idx}");
        tp_app.apply_plugin_task_event(plugin_task_started(
            "tools", &task_id, "shell", &task_id, None,
        ));
        tp_app.apply_plugin_task_event(PluginTaskEvent::Finished {
            plugin_name: "tools".into(),
            params: TaskFinishedParams {
                task_id,
                state: TaskFinalState::Completed,
                exit_code: Some(0),
                summary: None,
                session_id: None,
            },
        });
    }
    tp_app.close_entry_viewer();
    match tp_app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => {
            assert_ne!(
                state.task_id,
                TaskId::Plugin {
                    plugin_name: "tools".into(),
                    task_id: "job-ev".into(),
                },
                "closing EntryViewer must resync TaskPreview away from pruned task"
            );
        }
        other => panic!("expected resynchronized TaskPreview, got {other:?}"),
    }
}

#[test]
fn entry_viewer_preemption_wrapping_task_preview_clears_preview_cache() {
    let mut preempt_app = test_app();
    preempt_app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-preempt",
        "shell",
        "job-preempt",
        None,
    ));
    preempt_app.apply_plugin_task_event(PluginTaskEvent::Output {
        plugin_name: "tools".into(),
        params: TaskOutputParams {
            task_id: "job-preempt".into(),
            stream: TaskOutputStream::Stdout,
            chunk: "preview-line".into(),
            session_id: None,
        },
    });
    assert!(preempt_app.open_task_preview(0));
    _ = render_buffer(&preempt_app, 90, 16);
    assert!(
        preempt_app
            .task_preview_render_cache()
            .borrow()
            .total_lines()
            > 0
    );
    assert!(preempt_app.open_entry_viewer(EntryViewerSource::TaskPreview, 0));
    let _rx2 = enqueue_bash_permission(&mut preempt_app, "echo preempt");
    assert!(preempt_app.fullscreen().is_none());
    assert_eq!(
        preempt_app
            .task_preview_render_cache()
            .borrow()
            .total_lines(),
        0,
        "preempting EntryViewer wrapping TaskPreview must clear preview render cache"
    );
}

#[test]
fn custom_command_prefix_updates_empty_prompt_plugin_notice_and_queued_compact() {
    let mut cfg = TuiConfig::default();
    cfg.input.triggers.command = ':';
    cfg.show_welcome = false;

    let mut app = test_app();
    app.apply_tui_config(cfg);

    let empty_screen = render_to_string(&app, 80, 12);
    assert!(
        empty_screen.contains("(:help for commands)"),
        "empty transcript prompt must honor custom prefix:\n{empty_screen}"
    );

    app.mark_plugin_unavailable("alpha");
    let notice = app
        .notices()
        .primary()
        .expect("unavailable plugin notice active");
    assert_eq!(notice.action_hint.as_deref(), Some("click or :plugin"));

    app.submit_user_message("turn 1".into(), Vec::new());
    app.queue_pending_compact(None);
    let compact_notice = app
        .notices()
        .get("compact.queued")
        .expect("queued compact notice");
    let message = &compact_notice.message;
    assert!(
        message.contains("Queued :compact"),
        "queued compact notice must honor custom prefix: {message:?}"
    );
}

#[test]
fn dynamic_toggle_expand_keybind_updates_hints_rewind_and_task_preview_footers() {
    let mut rebound = Keymap::default();
    rebound.unbind_command(CommandId::ToggleExpand);
    rebound.bind(
        "ctrl+t".parse::<KeySequence>().expect("ctrl+t"),
        CommandId::ToggleExpand,
    );

    let mut cfg = TuiConfig::default();
    cfg.hints.enabled = true;
    cfg.hints.cooldown_secs = 0;

    let mut app = test_app().with_keymap(rebound);
    app.apply_tui_config(cfg);
    app.submit_user_message("turn 1".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "t1".into(),
        name: "read".into(),
        content: "ok".into(),
        is_error: false,
        display: None,
    });
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("turn 1")],
    });
    app.evaluate_hints();
    let active_hint = app
        .hint_engine_mut()
        .active()
        .expect("collapsed tools hint should activate after apply_tui_config");
    let text = &active_hint.text;
    assert!(
        text.contains("Ctrl+T"),
        "App::with_keymap + apply_tui_config must reflect rebound ToggleExpand: {text:?}"
    );

    // Rewind footer: rebound `Ctrl+T expand` flips to `Ctrl+T collapse` when expanded.
    type_text(&mut app, "/rewind");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(render_to_string(&app, 110, 16).contains("Ctrl+T expand"));
    app.handle_key(ctrl('t'));
    assert!(render_to_string(&app, 110, 16).contains("Ctrl+T collapse"));
    app.handle_key(key(KeyCode::Esc));

    // Task preview footer: rebound `Ctrl+T collapse` flips to `Ctrl+T expand`.
    app.apply_plugin_task_event(plugin_task_started(
        "tools", "job-1", "shell", "checking", None,
    ));
    assert!(app.open_task_preview(0));
    assert!(render_to_string(&app, 110, 16).contains("Ctrl+T collapse"));
    app.handle_key(ctrl('t'));
    assert!(render_to_string(&app, 110, 16).contains("Ctrl+T expand"));
    app.handle_key(key(KeyCode::Esc));

    // Unbound ToggleExpand omits the expand / collapse hint in both Rewind and TaskPreview.
    let mut unbound = Keymap::default();
    unbound.unbind_command(CommandId::ToggleExpand);
    let mut unbound_app = test_app().with_keymap(unbound);
    unbound_app.submit_user_message("turn 1".into(), Vec::new());
    unbound_app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::user("turn 1")],
    });
    type_text(&mut unbound_app, "/rewind");
    assert_eq!(unbound_app.handle_key(key(KeyCode::Enter)), None);
    let unbound_rewind = render_to_string(&unbound_app, 110, 16);
    assert!(!unbound_rewind.contains("expand") && !unbound_rewind.contains("collapse"));
    unbound_app.handle_key(key(KeyCode::Esc));

    unbound_app.apply_plugin_task_event(plugin_task_started(
        "tools", "job-1", "shell", "checking", None,
    ));
    assert!(unbound_app.open_task_preview(0));
    let unbound_preview = render_to_string(&unbound_app, 110, 16);
    assert!(!unbound_preview.contains("expand") && !unbound_preview.contains("collapse"));
}

#[test]
fn resume_preview_renders_attachment_chips_across_presets() {
    let img = sample_attachment("image/png", "shot.png");
    let pdf = sample_attachment("application/pdf", "spec.pdf");
    let single_msg = Message::user_blocks(vec![
        ContentBlock::Text {
            text: "Look at ".into(),
            citations: Vec::new(),
        },
        img.clone(),
    ]);
    let multi_msg = Message::user_blocks(vec![img, pdf]);

    for (preset, expected_single, expected_multi) in [
        (
            "default",
            "[◫ Image #1: shot.png]",
            "[◫ Image #2: shot.png] [◫ PDF #3: spec.pdf]",
        ),
        (
            "nerd",
            "[\u{f03e} Image #1: shot.png]",
            "[\u{f03e} Image #2: shot.png] [\u{f1c1} PDF #3: spec.pdf]",
        ),
        (
            "ascii",
            "[Image #1: shot.png]",
            "[Image #2: shot.png] [PDF #3: spec.pdf]",
        ),
    ] {
        let preset_table = load_builtin_tui_preset(preset).expect("load preset");
        let mut cfg =
            resolve_tui_config(None, Some(&preset_table), &toml::Table::new()).expect("resolve");
        cfg.layout.panes.sessions = crate::app::DockSlot::Bottom;
        let (mut app, _store) = test_app_with_sessions([SessionSeed::new("s-att")
            .title("Attachments")
            .messages(vec![
                single_msg.clone(),
                Message::assistant("ok"),
                multi_msg.clone(),
            ])]);
        app.apply_tui_config(cfg);

        type_text(&mut app, "/resume");
        app.handle_key(key(KeyCode::Enter));
        let buf = render_buffer(&app, 110, 16);
        let screen = buffer_text(&buf);
        assert!(
            screen.contains(expected_single) && screen.contains(expected_multi),
            "preset={preset}: /resume preview must render unified chips:\n{screen}"
        );
        let chip_pos = find_text(&buf, expected_single);
        assert_cell_style(
            &buf[(chip_pos.0, chip_pos.1)],
            app.theme().attachment_chip_style(),
            preset,
            "/resume preview chip",
        );
    }
}

#[test]
fn entry_viewer_and_rewind_render_attachment_chips_with_expected_styles() {
    let img = sample_attachment("image/png", "shot.png");
    let pdf = sample_attachment("application/pdf", "spec.pdf");
    let single_msg = Message::user_blocks(vec![
        ContentBlock::Text {
            text: "Look at ".into(),
            citations: Vec::new(),
        },
        img.clone(),
    ]);
    let multi_msg = Message::user_blocks(vec![img, pdf]);

    let mut viewer_app = test_app().with_messages(vec![multi_msg]);
    assert!(viewer_app.open_entry_viewer(EntryViewerSource::Transcript, 0));
    let default_buf = render_buffer(&viewer_app, 80, 12);
    let default_screen = buffer_text(&default_buf);
    assert!(
        default_screen.contains("[◫ Image #1: shot.png] [◫ PDF #2: spec.pdf]"),
        "entry viewer default preset:\n{default_screen}"
    );
    let chip_pos = find_text(&default_buf, "[◫ Image #1: shot.png]");
    assert_cell_style(
        &default_buf[(chip_pos.0, chip_pos.1)],
        viewer_app.theme().attachment_chip_style(),
        "entry viewer",
        "chip",
    );

    let nerd_table = load_builtin_tui_preset("nerd").expect("nerd preset");
    let nerd_cfg =
        resolve_tui_config(None, Some(&nerd_table), &toml::Table::new()).expect("resolve nerd");
    viewer_app.apply_tui_config(nerd_cfg);
    let nerd_screen = render_to_string(&viewer_app, 80, 12);
    assert!(
        nerd_screen.contains("[\u{f03e} Image #1: shot.png] [\u{f1c1} PDF #2: spec.pdf]"),
        "entry viewer must re-render on glyph preset change:\n{nerd_screen}"
    );
    assert_eq!(
        entry_viewer_copy_text(&viewer_app.entries()[0]).as_deref(),
        Some("[Image #1: shot.png] [PDF #2: spec.pdf]"),
        "entry viewer copy must emit plain text without PUA glyphs"
    );

    let mut rewind_app = test_app().with_messages(vec![single_msg, Message::assistant("done")]);
    type_text(&mut rewind_app, "/rewind");
    rewind_app.handle_key(key(KeyCode::Enter));
    let rewind_buf = render_buffer(&rewind_app, 80, 14);
    let chip_pos = find_text(&rewind_buf, "[◫ Image #1: shot.png]");
    let body_pos = find_text(&rewind_buf, "Look at");
    let selected_style = rewind_app.theme().overlay.selected;
    assert_cell_style(
        &rewind_buf[(chip_pos.0, chip_pos.1)],
        selected_style,
        "rewind selected",
        "chip",
    );
    assert_cell_style(
        &rewind_buf[(body_pos.0, body_pos.1)],
        selected_style,
        "rewind selected",
        "body",
    );
}

fn sample_attachment(media_type: &str, filename: &str) -> ContentBlock {
    ContentBlock::Attachment {
        media_type: media_type.into(),
        filename: Some(filename.into()),
        source: AttachmentSource::Base64 {
            data: "AAAA".into(),
        },
    }
}
