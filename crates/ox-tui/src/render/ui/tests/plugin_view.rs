use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ox_core::message::Message;
use ox_core::test_support::TEST_MODEL;
use ratatui::style::Color;
use serde_json::json;

use super::{key, render_buffer, type_text};
use crate::app::{App, AppAction, FullscreenMode};
use crate::notices::NoticeSeverity;
use crate::render::hit_map::{HitTarget, PluginViewFooterAction};
use crate::render::plugin_view_types::CachedPluginView;
use crate::style::config::{TuiConfig, load_builtin_tui_preset, resolve_tui_config};
use crate::test_support::buffer_snapshot;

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
    assert!(screen.contains("c copy"));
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
    let (copy_col, copy_row) =
        find_target(HitTarget::PluginViewAction(PluginViewFooterAction::Copy)).expect("copy hit");
    let (close_col, close_row) =
        find_target(HitTarget::PluginViewAction(PluginViewFooterAction::Close)).expect("close hit");

    assert!(matches!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: copy_col,
            row: copy_row,
            modifiers: KeyModifiers::NONE,
        }),
        Some(AppAction::CopyToClipboard(text)) if text.contains("Overview Header")
    ));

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

#[test]
fn render_plugin_view_width_matrix_handles_narrow_pills_scope_header_overflow_and_empty_body() {
    let view = CachedPluginView::from_value(json!({
        "title": "Diagnostics",
        "filters": [
            { "id": "24h", "label": "24h", "args": "24h" },
            { "id": "30d", "label": "30d", "args": "30d" },
            { "id": "all", "label": "All time", "args": "all" },
        ],
        "active_filter": "30d",
        "footer": "custom",
        "tabs": [
            {
                "id": "overview",
                "label": "Overview",
                "filterable": true,
                "lines": [],
            },
            {
                "id": "errors",
                "label": "Errors",
                "scope_label": "Current workspace scope",
                "filterable": false,
                "lines": ["Error: failed to fetch"],
            },
        ],
    }))
    .expect("valid view");

    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view("ox-diag".into(), "diag".into(), view, "30d".into(), (36, 8));
    let narrow_filter = buffer_snapshot(&render_buffer(&app, 36, 8));
    assert!(narrow_filter.contains("[30d]"));
    assert!(narrow_filter.contains("No data available for this tab."));

    let overflow = buffer_snapshot(&render_buffer(&app, 14, 6));
    assert_ne!(overflow, "");

    app.handle_key(key('2'));
    let narrow_scope = buffer_snapshot(&render_buffer(&app, 36, 8));
    assert!(narrow_scope.contains("Error: failed to fetch"));
    assert!(narrow_scope.contains("Cur"));

    _ = render_buffer(&app, 4, 2);
}

#[test]
fn render_fullscreen_notice_replaces_footer_hints_and_restores_on_clear() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_multi_tab_view(),
        "30d".into(),
        (90, 12),
    );
    app.set_fullscreen_notice(
        NoticeSeverity::Info,
        "Copied 4 lines (72 bytes) to clipboard",
        Duration::from_secs(4),
    );

    let with_notice = buffer_snapshot(&render_buffer(&app, 90, 12));
    assert!(with_notice.contains("Copied 4 lines (72 bytes) to clipboard"));
    assert!(!with_notice.contains("q/Esc close"));

    app.clear_fullscreen_notice();
    let restored = buffer_snapshot(&render_buffer(&app, 90, 12));
    assert!(!restored.contains("Copied 4 lines"));
    assert!(restored.contains("c copy"));
    assert!(restored.contains("q/Esc close"));

    let mut rewind_app = App::new(TEST_MODEL).with_messages(vec![Message::user("hello")]);
    type_text(&mut rewind_app, "/rewind");
    rewind_app.handle_key(key(KeyCode::Enter));
    rewind_app.set_fullscreen_notice(
        NoticeSeverity::Error,
        "failed to copy to clipboard: broken pipe",
        Duration::from_secs(4),
    );
    let rewind_notice = buffer_snapshot(&render_buffer(&rewind_app, 90, 12));
    assert!(rewind_notice.contains("failed to copy to clipboard: broken pipe"));
    assert!(!rewind_notice.contains("Enter rewind"));

    let scrollable_lines: Vec<String> = (1..=30).map(|i| format!("Row {i:02}")).collect();
    let scrollable_view = CachedPluginView::from_value(json!({
        "title": "Logs",
        "lines": scrollable_lines,
    }))
    .expect("valid scrollable view");
    let mut scroll_app = App::new(TEST_MODEL).with_tui_config(config_for_preset("ascii"));
    scroll_app.open_plugin_view(
        "ox-logs".into(),
        "logs".into(),
        scrollable_view,
        String::new(),
        (48, 12),
    );
    scroll_app.set_fullscreen_notice(
        NoticeSeverity::Warn,
        "Copied 30 lines (204800 bytes) to clipboard (large payload may be truncated by terminal)",
        Duration::from_secs(4),
    );
    let scroll_screen = buffer_snapshot(&render_buffer(&scroll_app, 48, 12));
    let footer_row = scroll_screen.lines().last().expect("footer row");
    assert!(footer_row.contains("Copied 30 lines"));
    assert!(footer_row.contains("..."));
    assert!(footer_row.contains("1-8 / 30"));
    assert!(
        footer_row.find("...").expect("ellipsis") + 3
            < footer_row.find("1-8 / 30").expect("scroll indicator"),
        "truncated notice and scroll indicator must not overlap: {footer_row:?}"
    );
}

fn config_for_preset(preset: &str) -> TuiConfig {
    let table = load_builtin_tui_preset(preset).expect("load builtin preset");
    resolve_tui_config(None, Some(&table), &toml::Table::new()).expect("resolve builtin preset")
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
                    "\x1b[1;38;2;137;180;250mOverview Header\x1b[0m",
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
