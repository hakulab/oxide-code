use std::time::Duration;

use crossterm::event::KeyCode;
use insta::assert_snapshot;
use ox_core::agent::{AgentEvent, CancellationToken, DetachHandle};
use ox_core::message::Message;
use ox_core::subagent::TeammateState;
use ox_core::test_support::SessionSeed;
use unicode_width::UnicodeWidthStr as _;

use super::{
    key, render_buffer, render_snapshot, render_snapshot_matrix, render_to_string, test_app,
    test_app_with_sessions, type_text,
};
use crate::app::App;
use crate::input::overlay::Overlay;
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::style::config::{LayoutSlot, TuiConfig};
use crate::test_support::{row_text, spawn_subagent_event};

const NARROW_OVERLAY_WIDTHS: [u16; 3] = [20, 40, 80];

#[test]
fn narrow_header_subagent_strip_and_activity_indicator_truncate_gracefully() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = test_app()
        .with_cwd("/home/u/projects/oxide-code-workspace")
        .with_tui_config(cfg);
    app.apply_team_event(spawn_subagent_event(
        "reviewer",
        "auditing narrow width rendering",
        TeammateState::Running,
    ));
    app.apply_team_event(spawn_subagent_event("tester", "", TeammateState::Waiting));
    app.submit_user_message("run checks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "very_long_diagnostic_tool_name".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(12)));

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

#[test]
fn narrow_activity_indicator_drops_detach_hint_whole_without_truncating_shortcut() {
    let detach = DetachHandle::new();
    let _guard = detach.arm_for_test(CancellationToken::new());
    let mut app = test_app();
    app.set_active_detach(Some(detach));
    app.submit_user_message("run checks".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.set_turn_started_at(app.task_clock_now().checked_sub(Duration::from_secs(125)));

    // Full line: "⣾ Running bash... (2m05s) · Ctrl+B Ctrl+B background" (width 52).
    let exact_fit = render_to_string(&app, 52, 12);
    let fit_row = exact_fit
        .lines()
        .find(|row| row.contains("Running bash..."))
        .expect("activity row at exact width");
    assert!(
        fit_row.contains("⣾ Running bash... (2m05s) · Ctrl+B Ctrl+B background"),
        "expected full detach hint at width 52, got: {fit_row:?}"
    );

    // One column narrower must drop the entire detach hint instead of truncating the shortcut.
    let dropped = render_to_string(&app, 51, 12);
    let dropped_row = dropped
        .lines()
        .find(|row| row.contains("Running bash..."))
        .expect("activity row at width 51");
    assert!(
        dropped_row.contains("⣾ Running bash... (2m05s)"),
        "expected label and elapsed preserved at width 51, got: {dropped_row:?}"
    );
    assert!(
        !dropped_row.contains("Ctrl+B") && !dropped_row.contains("background"),
        "detach hint must drop whole without partial shortcut, got: {dropped_row:?}"
    );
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
    let app = test_app().with_tui_config(cfg);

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
    let mut app = test_app().with_tui_config(cfg);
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
                .position(|row| row.contains("✦ Tip"))
                .expect("Tip row");
            let tip_block = rows[tip_start..].join("\n  ");
            format!("width={width}:\n  {tip_block}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(summary, @"
    width=100:
       ✦ Tip  Press Ctrl+O to expand collapsed tool output · Esc dismiss
    width=80:
       ✦ Tip  Press Ctrl+O to expand collapsed tool output · Esc dismiss
    width=60:
       ✦ Tip  Press Ctrl+O to expand collapsed tool output · Esc
      dismiss
    width=50:
       ✦ Tip  Press Ctrl+O to expand collapsed tool
      output · Esc dismiss
    width=40:
       ✦ Tip  Press Ctrl+O to expand collapsed
      tool output · Esc dismiss
    width=20:
       ✦ Tip  Press Ctrl+O
      to expand collapsed…
    ");
}

#[test]
fn narrow_contextual_tip_preserves_pill_padding_and_wraps_cjk_body() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    let mut app = test_app().with_tui_config(cfg);
    app.hint_engine_mut()
        .push_dynamic("test.cjk_pill", "你 好世界测试", 100);
    app.evaluate_hints();

    let pill_bg = app
        .theme()
        .chrome
        .status_bar
        .bg
        .expect("default theme status_bar bg");

    // `badge_w == 7` (" ✦ Tip "): widths 7..=9 stack the pill intact on row 0 above the CJK body.
    // Width 10 (`badge_w + 3`) places the first 2-column CJK glyph beside the intact pill.
    for (width, expected_row0, expected_row1) in [
        (10_u16, " ✦ Tip  你", "好世界测…"),
        (9, " ✦ Tip", "你 好世…"),
        (7, " ✦ Tip", "你 好…"),
    ] {
        let buf = render_buffer(&app, width, 16);
        let tip_y = (0..16_u16)
            .find(|&y| row_text(&buf, y).contains("✦ Tip"))
            .unwrap_or_else(|| panic!("width={width}: missing tip row"));

        assert_eq!(
            row_text(&buf, tip_y).trim_end_matches(' '),
            expected_row0,
            "width={width}: row 0"
        );
        assert_eq!(
            row_text(&buf, tip_y + 1).trim_end_matches(' '),
            expected_row1,
            "width={width}: row 1"
        );
        for col in 0..7_u16 {
            assert_eq!(
                buf[(col, tip_y)].bg,
                pill_bg,
                "width={width}: pill cell col {col} must keep pill background"
            );
        }
    }

    for (width, expected_row0, expected_row1) in [(6_u16, " ✦ Tip", "你 好…"), (3, " ✦", "Ti…")]
    {
        let rendered = render_snapshot(&app, width, 16);
        let rows: Vec<&str> = rendered.lines().collect();
        let tip_start = rows
            .iter()
            .position(|row| row.contains('✦'))
            .unwrap_or_else(|| panic!("width={width}: missing tip row:\n{rendered}"));
        assert_eq!(
            rows.len() - tip_start,
            2,
            "width={width}: expected 2-row clamped tip:\n{rendered}"
        );
        assert_eq!(rows[tip_start], expected_row0, "width={width}: row 0");
        assert_eq!(rows[tip_start + 1], expected_row1, "width={width}: row 1");
    }

    for width in [0_u16, 1] {
        let rendered = render_snapshot(&app, width, 16);
        for row in rendered.lines() {
            assert!(
                row.width() <= usize::from(width),
                "width={width}: row overflowed: {row:?}"
            );
        }
    }

    // A 55-col token after an 8-col badge indent overflows width 60 if OptimalFit's
    // overflow_penalty is smaller than the raggedness cost of leaving 52 columns empty on row 0.
    let long_token = "a".repeat(55);
    let mut wide_app = test_app().with_tui_config(TuiConfig::default());
    wide_app
        .hint_engine_mut()
        .push_dynamic("test.long_token", &long_token, 100);
    wide_app.evaluate_hints();
    let rendered = render_snapshot(&wide_app, 60, 14);
    for row in rendered.lines() {
        assert!(row.width() <= 60, "width=60: row overflowed: {row:?}");
    }
    let rows: Vec<&str> = rendered.lines().collect();
    let tip_y = rows
        .iter()
        .position(|row| row.contains("✦ Tip"))
        .unwrap_or_else(|| panic!("missing tip row:\n{rendered}"));
    assert_eq!(rows[tip_y], " ✦ Tip");
    assert!(
        rows[tip_y + 1].starts_with(&long_token),
        "long token should wrap intact onto row 1:\n{rendered}"
    );
}

#[test]
fn narrow_select_overlay_truncates_gracefully() {
    let mut app = test_app();
    app.open_overlay(Overlay::select(
        "Select Active Provider Model",
        vec![
            "very-long-model-identifier-with-version-suffix-20260101".into(),
            "short".into(),
        ],
    ));

    assert_snapshot!(render_width_matrix(&app, &NARROW_OVERLAY_WIDTHS, 16));
}

#[test]
fn narrow_confirm_overlay_truncates_gracefully() {
    let mut app = test_app();
    app.open_overlay(Overlay::confirm(
        "Approve tool execution",
        "Allow bash to run a very long diagnostic command across the workspace?",
    ));

    assert_snapshot!(render_width_matrix(&app, &NARROW_OVERLAY_WIDTHS, 16));
}

#[test]
fn narrow_palette_overlay_truncates_gracefully() {
    let mut app = test_app();
    app.open_palette();

    assert_snapshot!(render_width_matrix(&app, &NARROW_OVERLAY_WIDTHS, 20));

    for tiny in [0_u16, 1, 2, 5] {
        _ = render_to_string(&app, tiny, 12);
    }
}

#[test]
fn narrow_completion_popup_truncates_gracefully() {
    let mut app = test_app();
    app.set_active_trigger(Some(ActiveTrigger {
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

    assert_snapshot!(render_width_matrix(&app, &NARROW_OVERLAY_WIDTHS, 16));
}

#[test]
fn narrow_resume_fits_search_bar_session_list_and_footer_across_widths() {
    let app = open_narrow_resume_app();

    assert_snapshot!(render_width_matrix(&app, &[100, 80, 60, 50, 40, 20], 12));

    for tiny in [0_u16, 1, 2] {
        _ = render_to_string(&app, tiny, 8);
    }
}

#[test]
fn narrow_rewind_footer_drops_lower_priority_hints_without_mid_token_clipping() {
    let mut app = test_app().with_messages(vec![
        Message::user("first prompt"),
        Message::assistant("first answer"),
        Message::user("second prompt"),
        Message::assistant("second answer"),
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

fn render_width_matrix(app: &App, widths: &[u16], height: u16) -> String {
    render_snapshot_matrix(widths.iter().map(|&width| {
        (
            format!("width {width}"),
            render_snapshot(app, width, height),
        )
    }))
}

fn open_narrow_resume_app() -> App {
    let (mut app, _store) = test_app_with_sessions([SessionSeed::new("session-long-1")
        .title("Implement narrow-width responsive TUI chrome fitting across all surfaces")
        .working_dir("/home/u/projects/oxide-code")
        .message(Message::user("hello narrow world"))]);
    app = app
        .with_cwd("/home/u/projects/oxide-code")
        .with_session_id("session-long-1");
    type_text(&mut app, "/resume");
    app.handle_key(key(KeyCode::Enter));
    app
}
