use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::AgentEvent;

use super::render_to_string;
use crate::app::{App, SubagentState, SubagentStatus};
use crate::input::overlay::Overlay;
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::style::config::{LayoutSlot, TuiConfig};

#[test]
fn narrow_rewind_footer_drops_lower_priority_hints_without_mid_token_clipping() {
    let mut app = App::new("gemini-4-hydrogen").with_messages(vec![
        ox_core::message::Message::user("first prompt"),
        ox_core::message::Message::assistant("first answer"),
        ox_core::message::Message::user("second prompt"),
        ox_core::message::Message::assistant("second answer"),
    ]);
    for ch in "/rewind".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let cases: &[(u16, &[&str], &[&str])] = &[
        (
            104,
            &[
                "Rewind [turn 2/2]",
                "↑/↓ turn",
                "Shift+↑/↓ scroll",
                "Ctrl+O expand",
                "Enter rewind",
                "f fork",
                "Esc cancel",
            ],
            &[],
        ),
        (
            98,
            &[
                "Rewind [turn 2/2]",
                "↑/↓ turn",
                "Shift+↑/↓ scroll",
                "Enter rewind",
                "f fork",
                "Esc cancel",
            ],
            &["Ctrl+O"],
        ),
        (
            80,
            &[
                "Rewind [turn 2/2]",
                "↑/↓ turn",
                "Enter rewind",
                "f fork",
                "Esc cancel",
            ],
            &["Ctrl+O expand"],
        ),
        (
            60,
            &[
                "Rewind [turn 2/2]",
                "↑/↓ turn",
                "Enter rewind",
                "Esc cancel",
            ],
            &["Shift+↑/↓", "Ctrl+O", "f fork"],
        ),
        (
            50,
            &["Rewind [turn 2/2]", "Enter rewind", "Esc cancel"],
            &["↑/↓", "Shift+↑/↓", "Ctrl+O", "f fork"],
        ),
        (
            40,
            &["Rewind [turn 2/2]", "Enter rewind"],
            &["Esc", "↑/↓", "Shift+↑/↓", "Ctrl+O", "f fork"],
        ),
        (
            20,
            &["Rewind [turn 2/2]"],
            &["Enter", "Esc", "↑/↓", "f fork"],
        ),
        (14, &["Rewind [turn …"], &["Enter", "Esc"]),
    ];

    for &(width, must_contain, must_omit) in cases {
        let rendered = render_to_string(&app, width, 12);
        let footer = rendered.lines().last().expect("rewind footer row");

        for expected in must_contain {
            assert!(
                footer.contains(expected),
                "width={width}: expected `{expected}` in footer `{footer}`"
            );
        }
        for omitted in must_omit {
            assert!(
                !footer.contains(omitted),
                "width={width}: unexpected `{omitted}` in footer `{footer}`"
            );
        }
    }

    for tiny in [0_u16, 1, 2] {
        _ = render_to_string(&app, tiny, 8);
    }
}

fn open_narrow_resume_app() -> App {
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        ox_core::session::SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session(
                "session-long-1",
                "Implement narrow-width responsive TUI chrome fitting across all surfaces",
                "claude-sonnet-4-5-20250929",
                "/home/u/projects/oxide-code",
            )
            .unwrap();
        guard
            .append_message(
                "session-long-1",
                &ox_core::message::Message::user("hello narrow world"),
            )
            .unwrap();
    }

    let mut app = App::new("claude-sonnet-4-5-20250929")
        .with_cwd("/home/u/projects/oxide-code")
        .with_session_id("session-long-1")
        .with_session_store(store);
    for ch in "/resume".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app
}

#[test]
fn narrow_resume_fits_search_bar_session_list_and_footer_across_widths() {
    let app = open_narrow_resume_app();

    let footer_cases: &[(u16, &[&str], &[&str])] = &[
        (
            100,
            &[
                "↑/↓ select",
                "Tab scope",
                "Enter resume",
                "Ctrl+F fork",
                "Ctrl+R rename",
                "Ctrl+D delete",
                "Esc close",
            ],
            &[],
        ),
        (
            80,
            &[
                "↑/↓ select",
                "Tab scope",
                "Enter resume",
                "Ctrl+E preview",
                "Ctrl+F fork",
                "Esc close",
            ],
            &["Ctrl+D", "Ctrl+R"],
        ),
        (
            60,
            &["↑/↓ select", "Tab scope", "Enter resume", "Esc close"],
            &["Ctrl+E", "Ctrl+D", "Ctrl+R", "Ctrl+F"],
        ),
        (
            50,
            &["↑/↓ select", "Tab scope", "Enter resume", "Esc close"],
            &["Ctrl+E", "Ctrl+D"],
        ),
        (
            40,
            &["↑/↓ select", "Enter resume", "Esc close"],
            &["Tab", "Ctrl+E", "Ctrl+D"],
        ),
        (
            20,
            &["Enter resume"],
            &["Esc", "Tab", "↑/↓", "Ctrl+E", "Ctrl+D"],
        ),
    ];

    for &(width, must_contain, must_omit) in footer_cases {
        let rendered = render_to_string(&app, width, 12);
        let rows: Vec<&str> = rendered.lines().collect();
        let search_row = rows[0];
        let title_row = rows[1];
        let meta_row = rows[2];
        let footer = rows.last().expect("resume footer row");

        for expected in must_contain {
            assert!(
                footer.contains(expected),
                "width={width}: expected `{expected}` in footer `{footer}`"
            );
        }
        for omitted in must_omit {
            assert!(
                !footer.contains(omitted),
                "width={width}: unexpected `{omitted}` in footer `{footer}`"
            );
        }

        if width >= 40 {
            assert!(
                search_row.contains("[Current Folder]") && search_row.contains("(1/1)"),
                "width={width}: search bar `{search_row}`"
            );
        }
        if width <= 60 {
            assert!(
                title_row.contains('…'),
                "width={width}: expected truncated session title in `{title_row}`"
            );
            assert!(
                meta_row.contains('…'),
                "width={width}: expected truncated session metadata in `{meta_row}`"
            );
        }
        if (40..=60).contains(&width) {
            assert!(
                title_row.contains("[current]"),
                "width={width}: expected [current] badge preserved in `{title_row}`"
            );
        }
    }

    for tiny in [0_u16, 1, 2] {
        _ = render_to_string(&app, tiny, 8);
    }
}

#[test]
fn narrow_composer_hints_and_dynamic_tip_wrapping() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    let app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

    let hint_cases: &[(u16, &[&str], &[&str])] = &[
        (
            100,
            &[
                "Enter send",
                "Shift+Enter newline",
                "Ctrl+O expand",
                "/help",
                "Ctrl+C quit",
            ],
            &[],
        ),
        (
            80,
            &[
                "Enter send",
                "Shift+Enter newline",
                "Ctrl+O expand",
                "/help",
                "Ctrl+C quit",
            ],
            &[],
        ),
        (
            60,
            &["Enter send", "Shift+Enter newline", "/help", "Ctrl+C quit"],
            &["Ctrl+O"],
        ),
        (
            50,
            &["Enter send", "Ctrl+O expand", "/help", "Ctrl+C quit"],
            &["Shift+Enter"],
        ),
        (
            40,
            &["Enter send", "/help", "Ctrl+C quit"],
            &["Shift+Enter", "Ctrl+O"],
        ),
        (20, &["Enter send", "/help"], &["Ctrl+C", "Shift+Enter"]),
    ];

    for &(width, must_contain, must_omit) in hint_cases {
        let rendered = render_to_string(&app, width, 14);
        let hint_row = rendered.lines().last().expect("hints row");

        for expected in must_contain {
            assert!(
                hint_row.contains(expected),
                "width={width}: expected `{expected}` in hints `{hint_row}`"
            );
        }
        for omitted in must_omit {
            assert!(
                !hint_row.contains(omitted),
                "width={width}: unexpected `{omitted}` in hints `{hint_row}`"
            );
        }
    }
}

#[test]
fn narrow_contextual_tip_wraps_dynamically_up_to_two_rows() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
    app.hint_engine_mut().push_dynamic(
        "test.wrap",
        "Press Ctrl+O to expand collapsed tool output",
        100,
    );
    app.evaluate_hints();

    for (width, expected_rows, expect_dismiss, expect_ellipsis) in [
        (100_u16, 1_usize, true, false),
        (80, 1, true, false),
        (60, 2, true, false),
        (50, 2, true, false),
        (40, 2, true, false),
        (20, 2, false, true),
    ] {
        let rendered = render_to_string(&app, width, 16);
        let rows: Vec<&str> = rendered.lines().collect();
        let tip_start = rows
            .iter()
            .position(|row| row.contains("Tip:"))
            .expect("Tip row");
        let tip_rows = &rows[tip_start..];
        let joined = tip_rows
            .iter()
            .map(|row| row.trim())
            .collect::<Vec<_>>()
            .join(" ");

        assert_eq!(
            tip_rows.len(),
            expected_rows,
            "width={width}: tip_rows={tip_rows:?}"
        );
        assert_eq!(
            joined.contains("(Esc to dismiss)"),
            expect_dismiss,
            "width={width}: joined={joined:?}"
        );
        assert_eq!(
            joined.contains('…'),
            expect_ellipsis,
            "width={width}: joined={joined:?}"
        );
    }
}

#[test]
fn narrow_overlays_and_completion_popup_truncate_gracefully() {
    let widths = [20_u16, 40, 50, 60, 80, 100];

    for width in widths {
        let mut select_app = App::new("gemini-4-hydrogen");
        select_app.open_overlay(Overlay::select(
            "Select Active Provider Model",
            vec![
                "very-long-model-identifier-with-version-suffix-20260101".into(),
                "short".into(),
            ],
        ));
        let select_screen = render_to_string(&select_app, width, 16);
        assert!(select_screen.contains("short"), "select width={width}");
        if width <= 40 {
            assert!(
                !select_screen.contains("(Enter select"),
                "select title should drop hint at width={width}:\n{select_screen}"
            );
            assert!(
                select_screen.contains('…'),
                "select item should truncate at width={width}:\n{select_screen}"
            );
        }

        let mut confirm_app = App::new("gemini-4-hydrogen");
        confirm_app.open_overlay(Overlay::confirm(
            "Approve tool execution",
            "Allow bash to run a very long diagnostic command across the workspace?",
        ));
        let confirm_screen = render_to_string(&confirm_app, width, 16);
        assert!(confirm_screen.contains("[Yes]"), "confirm width={width}");
        if width <= 40 {
            assert!(
                confirm_screen.contains("workspace?") || confirm_screen.contains('…'),
                "confirm message should wrap completely or truncate at width={width}:\n{confirm_screen}"
            );
        }

        let mut palette_app = App::new("gemini-4-hydrogen");
        palette_app.open_palette();
        let palette_screen = render_to_string(&palette_app, width, 20);
        assert!(
            palette_screen.contains("Command") || palette_screen.contains('…'),
            "palette width={width}:\n{palette_screen}"
        );

        let mut comp_app = App::new("gemini-4-hydrogen");
        comp_app.set_active_trigger(Some(ActiveTrigger {
            prefix: '@',
            start_byte: 0,
            end_byte: 1,
            query: String::new(),
            candidates: vec![TriggerCandidate {
                label: "crates/ox-tui/src/render/statusline.rs".into(),
                insert_text: "@crates/ox-tui/src/render/statusline.rs".into(),
                description: "Built-in and external statusline renderer".into(),
                source_tag: "[file]",
            }],
            selected: 0,
        }));
        let comp_screen = render_to_string(&comp_app, width, 16);
        if width <= 40 {
            assert!(
                comp_screen.contains('…'),
                "completion row should truncate at width={width}:\n{comp_screen}"
            );
        } else if width >= 100 {
            assert!(
                comp_screen.contains("Built-in and external statusline renderer"),
                "completion full width={width}:\n{comp_screen}"
            );
        }
    }

    for tiny in [0_u16, 1, 2, 5] {
        let mut app = App::new("gemini-4-hydrogen");
        app.open_palette();
        _ = render_to_string(&app, tiny, 12);
    }
}

#[test]
fn narrow_header_subagent_strip_and_activity_indicator_truncate_gracefully() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = App::new("claude-sonnet-4-5-20250929")
        .with_cwd("/home/u/projects/oxide-code-workspace")
        .with_tui_config(cfg);
    app.upsert_subagent(SubagentStatus {
        id: "sub-1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("auditing narrow width rendering".into()),
    });
    app.upsert_subagent(SubagentStatus {
        id: "sub-2".into(),
        role: "tester".into(),
        state: SubagentState::Waiting,
    });
    app.submit_user_message("run checks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "very_long_diagnostic_tool_name".into(),
        arguments: serde_json::json!({}),
    });
    app.set_turn_started_at(Instant::now().checked_sub(Duration::from_secs(12)));

    let narrow = render_to_string(&app, 30, 16);
    let rows: Vec<&str> = narrow.lines().collect();
    let header_row = rows[0];
    assert!(header_row.contains("ox"), "header={header_row:?}");
    assert!(header_row.contains('…'), "header={header_row:?}");

    let subagent_row = rows
        .iter()
        .find(|row| row.contains("reviewer"))
        .expect("subagent strip row");
    assert!(subagent_row.contains('…'), "subagent={subagent_row:?}");

    let activity_row = rows
        .iter()
        .find(|row| row.contains("Running"))
        .expect("activity row");
    assert!(activity_row.contains("(12s)"), "activity={activity_row:?}");
    assert!(activity_row.contains('…'), "activity={activity_row:?}");

    for tiny in [0_u16, 1, 2, 5, 10] {
        _ = render_to_string(&app, tiny, 12);
    }
}
