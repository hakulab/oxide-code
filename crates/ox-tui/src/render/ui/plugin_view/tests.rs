use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ox_core::test_support::TEST_MODEL;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use serde_json::json;

use crate::app::{App, AppAction, FullscreenMode};
use crate::render::hit_map::{HitTarget, PluginViewFooterAction};
use crate::render::plugin_view_types::CachedPluginView;
use crate::render::ui::render;
use crate::style::config::{
    TuiConfig, TuiConfigPatch, load_builtin_tui_preset, resolve_tui_config,
};
use crate::test_support::{buffer_snapshot, key};

fn render_buffer(app: &App, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

fn config_for_preset(preset: &str) -> TuiConfig {
    let patch = load_builtin_tui_preset(preset).expect("load builtin preset");
    resolve_tui_config(None, Some(&patch), &TuiConfigPatch::default())
}

fn sample_multi_tab_view() -> CachedPluginView {
    CachedPluginView::from_value(json!({
        "title": "Stats",
        "filters": [
            { "id": "24h", "label": "24h", "args": "24h" },
            { "id": "7d", "label": "7d", "args": "7d" },
            { "id": "30d", "label": "30d", "args": "30d" },
            { "id": "all", "label": "All", "args": "all" },
        ],
        "active_filter": "30d",
        "tabs": [
            {
                "id": "overview",
                "label": "Overview",
                "scope_label": "Last 30 days",
                "filterable": true,
                "lines": [
                    concat!("\x1b[1;38;2;137;180;250m", "Overview Header", "\x1b[0m"),
                    "Body line 2",
                ],
            },
            {
                "id": "context",
                "label": "Context",
                "scope_label": "Current session",
                "filterable": false,
                "lines": ["Context body"],
            },
        ],
    }))
    .expect("valid sample multi-tab view")
}

#[test]
fn render_plugin_view_draws_chrome_ansi_lines_and_registers_hits() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_multi_tab_view(),
        "30d".into(),
        (90, 12),
    );

    let buf = render_buffer(&app, 90, 12);
    let screen = buffer_snapshot(&buf);
    assert!(screen.contains("Stats"));
    assert!(screen.contains("[1 Overview]"));
    assert!(screen.contains("2 Context"));
    assert!(screen.contains("[30d]"));
    assert!(screen.contains("Overview Header"));
    assert!(screen.contains("[/] filter"));
    assert!(screen.contains("q/Esc close"));

    assert_eq!(buf[(1, 2)].fg, Color::Rgb(137, 180, 250));

    let find_target = |target: HitTarget| -> Option<(u16, u16)> {
        for row in 0..12 {
            for col in 0..90 {
                if app.hit_map().borrow().hit_test(col, row) == Some(target) {
                    return Some((col, row));
                }
            }
        }
        None
    };

    let (tab_col, tab_row) = find_target(HitTarget::PluginViewTab(1)).expect("tab 1 hit");
    let (filter_col, filter_row) =
        find_target(HitTarget::PluginViewFilter(0)).expect("filter 0 hit");
    let (close_col, close_row) =
        find_target(HitTarget::PluginViewAction(PluginViewFooterAction::Close)).expect("close hit");

    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: filter_col,
            row: filter_row,
            modifiers: KeyModifiers::NONE,
        }),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "24h".into(),
        })
    );

    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: tab_col,
            row: tab_row,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    match app.fullscreen() {
        Some(FullscreenMode::PluginView(state)) => assert_eq!(state.active_tab, 1),
        other => panic!("expected PluginView, got {other:?}"),
    }

    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: close_col,
            row: close_row,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert!(app.fullscreen().is_none());
}

#[test]
fn render_plugin_view_single_tab_shorthand_hides_tab_bar_and_shows_scroll_indicator() {
    let lines: Vec<String> = (1..=30).map(|i| format!("Row {i:02}")).collect();
    let view = CachedPluginView::from_value(json!({
        "title": "Logs",
        "subtitle": "Live tail",
        "lines": lines,
    }))
    .expect("valid single-tab view");

    let mut app = App::new(TEST_MODEL).with_tui_config(config_for_preset("ascii"));
    app.open_plugin_view(
        "ox-logs".into(),
        "logs".into(),
        view,
        String::new(),
        (80, 12),
    );

    let screen = buffer_snapshot(&render_buffer(&app, 80, 12));
    assert!(screen.contains("Logs"));
    assert!(screen.contains("Live tail"));
    assert!(!screen.contains("[1 "));
    assert!(screen.contains("Row 01"));
    assert!(screen.contains("1-8 / 30"));

    app.handle_key(key('j'));
    app.handle_key(key('j'));
    let scrolled = buffer_snapshot(&render_buffer(&app, 80, 12));
    assert!(scrolled.contains("Row 03"));
    assert!(scrolled.contains("3-10 / 30"));
}
