use std::time::{Duration, Instant};

use crossterm::event::KeyCode;
use insta::assert_snapshot;
use ox_core::agent::AgentEvent;

use super::{key, render_snapshot, render_snapshot_matrix, render_to_string, type_text};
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
    type_text(&mut app, "/rewind");
    app.handle_key(key(KeyCode::Enter));

    let summary = [104_u16, 98, 80, 60, 50, 40, 20, 14]
        .into_iter()
        .map(|width| {
            let rendered = render_snapshot(&app, width, 12);
            let footer = rendered.lines().last().expect("rewind footer row");
            format!("{width:>3}: {footer}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(summary, @"
    104: Rewind [turn 2/2] · ↑/↓ turn · Shift+↑/↓ scroll · Ctrl+O expand · Enter rewind · f fork · Esc cancel
     98: Rewind [turn 2/2] · ↑/↓ turn · Shift+↑/↓ scroll · Enter rewind · f fork · Esc cancel
     80: Rewind [turn 2/2] · ↑/↓ turn · Enter rewind · f fork · Esc cancel
     60: Rewind [turn 2/2] · ↑/↓ turn · Enter rewind · Esc cancel
     50: Rewind [turn 2/2] · Enter rewind · Esc cancel
     40: Rewind [turn 2/2] · Enter rewind
     20: Rewind [turn 2/2]
     14: Rewind [turn …
    ");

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
                "claude-sonnet-5-5-20261201",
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

    let mut app = App::new("claude-sonnet-5-5-20261201")
        .with_cwd("/home/u/projects/oxide-code")
        .with_session_id("session-long-1")
        .with_session_store(store);
    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));
    app
}

#[test]
fn narrow_resume_fits_search_bar_session_list_and_footer_across_widths() {
    let app = open_narrow_resume_app();

    let matrix = render_snapshot_matrix(
        [100_u16, 80, 60, 50, 40, 20]
            .into_iter()
            .map(|width| (format!("width {width}"), render_snapshot(&app, width, 12))),
    );
    assert_snapshot!(matrix);

    for tiny in [0_u16, 1, 2] {
        _ = render_to_string(&app, tiny, 8);
    }
}

#[test]
fn narrow_composer_hints_drop_lower_priority_items() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    let app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

    let summary = [100_u16, 80, 60, 50, 40, 20]
        .into_iter()
        .map(|width| {
            let rendered = render_snapshot(&app, width, 14);
            let hint_row = rendered.lines().last().expect("hints row");
            format!("{width:>3}: {hint_row}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(summary, @"
    100: Enter send · Shift+Enter newline · Ctrl+O expand · /help · Ctrl+C quit
     80: Enter send · Shift+Enter newline · Ctrl+O expand · /help · Ctrl+C quit
     60: Enter send · Shift+Enter newline · /help · Ctrl+C quit
     50: Enter send · Ctrl+O expand · /help · Ctrl+C quit
     40: Enter send · /help · Ctrl+C quit
     20: Enter send · /help
    ");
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

    let summary = [100_u16, 80, 60, 50, 40, 20]
        .into_iter()
        .map(|width| {
            let rendered = render_snapshot(&app, width, 16);
            let rows: Vec<&str> = rendered.lines().collect();
            let tip_start = rows
                .iter()
                .position(|row| row.contains("Tip:"))
                .expect("Tip row");
            let tip_block = rows[tip_start..].join("\n  ");
            format!("width={width}:\n  {tip_block}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(summary, @"
    width=100:
      Tip: Press Ctrl+O to expand collapsed tool output  (Esc to dismiss)
    width=80:
      Tip: Press Ctrl+O to expand collapsed tool output  (Esc to dismiss)
    width=60:
      Tip: Press Ctrl+O to expand collapsed tool output  (Esc
      to dismiss)
    width=50:
      Tip: Press Ctrl+O to expand collapsed tool output
      (Esc to dismiss)
    width=40:
      Tip: Press Ctrl+O to expand collapsed
      tool output  (Esc to dismiss)
    width=20:
      Tip: Press Ctrl+O
      to expand collapsed…
    ");
}

#[test]
fn narrow_overlays_and_completion_popup_truncate_gracefully() {
    let widths = [20_u16, 40, 50, 60, 80, 100];

    let mut select_app = App::new("gemini-4-hydrogen");
    select_app.open_overlay(Overlay::select(
        "Select Active Provider Model",
        vec![
            "very-long-model-identifier-with-version-suffix-20260101".into(),
            "short".into(),
        ],
    ));

    let mut confirm_app = App::new("gemini-4-hydrogen");
    confirm_app.open_overlay(Overlay::confirm(
        "Approve tool execution",
        "Allow bash to run a very long diagnostic command across the workspace?",
    ));

    let mut palette_app = App::new("gemini-4-hydrogen");
    palette_app.open_palette();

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

    let surfaces = [
        ("select", &select_app, 16_u16),
        ("confirm", &confirm_app, 16),
        ("palette", &palette_app, 20),
        ("completion", &comp_app, 16),
    ];
    let matrix = render_snapshot_matrix(surfaces.into_iter().flat_map(|(name, app, height)| {
        widths.into_iter().map(move |width| {
            (
                format!("{name} width {width}"),
                render_snapshot(app, width, height),
            )
        })
    }));
    assert_snapshot!(matrix);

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
    let mut app = App::new("claude-sonnet-5-5-20261201")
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
        summary: None,
    });
    app.set_turn_started_at(Instant::now().checked_sub(Duration::from_secs(12)));

    let with_elapsed = render_to_string(&app, 30, 16);
    let activity_row = with_elapsed
        .lines()
        .find(|row| row.contains("Running"))
        .expect("activity row");
    assert!(activity_row.contains("(12s)"), "activity={activity_row:?}");
    assert!(activity_row.contains('…'), "activity={activity_row:?}");

    app.set_turn_started_at(None);
    assert_snapshot!(render_snapshot(&app, 30, 16));

    for tiny in [0_u16, 1, 2, 5, 10] {
        _ = render_to_string(&app, tiny, 12);
    }
}
