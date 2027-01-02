use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ox_core::message::Message;
use ox_core::test_support::TEST_MODEL;
use ratatui::style::Color;
use serde_json::json;

use super::{key, render_buffer, type_text};
use crate::app::{App, AppAction};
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
    assert!(screen.contains("↑/↓ scroll"));
    assert!(!screen.contains("j/k scroll"));
    assert!(screen.contains("c copy"));
    assert!(screen.contains("Esc/q close"));

    assert_eq!(buf[(3, 3)].fg, Color::Rgb(137, 180, 250));

    let find_target = |target: HitTarget| -> Option<(u16, u16)> {
        for row in 0..12 {
            for col in 0..90 {
                if app.hit_map().borrow().hit_test(col, row).as_ref() == Some(&target) {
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

    let click = |app: &mut App, column: u16, row: u16| {
        assert_eq!(
            app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }),
            None
        );
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };

    assert!(matches!(
        click(&mut app, copy_col, copy_row),
        Some(AppAction::CopyToClipboard(text)) if text.contains("Overview Header")
    ));

    assert_eq!(
        click(&mut app, filter_col, filter_row),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "24h".into(),
        })
    );

    assert_eq!(click(&mut app, tab_col, tab_row), None);
    let state = app.plugin_view().expect("expected open PluginView");
    assert_eq!(state.active_tab, 1);

    assert_eq!(click(&mut app, close_col, close_row), None);
    assert!(!app.is_plugin_view_open());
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
    assert!(screen.contains("1-6/30"));

    app.handle_key(key('j'));
    app.handle_key(key('j'));
    let scrolled = buffer_snapshot(&render_buffer(&app, 80, 12));
    assert!(scrolled.contains("Row 03"));
    assert!(scrolled.contains("3-8/30"));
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
    app.open_plugin_view(
        "ox-diag".into(),
        "diag".into(),
        view,
        "30d".into(),
        (40, 10),
    );
    let narrow_filter = buffer_snapshot(&render_buffer(&app, 40, 10));
    assert!(narrow_filter.contains("[30d]"));
    assert!(narrow_filter.contains("No data available for this tab."));

    let overflow = buffer_snapshot(&render_buffer(&app, 14, 6));
    assert_ne!(overflow, "");

    app.handle_key(key('2'));
    let narrow_scope = buffer_snapshot(&render_buffer(&app, 40, 10));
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
    assert!(!with_notice.contains("Esc/q close"));

    app.clear_fullscreen_notice();
    let restored = buffer_snapshot(&render_buffer(&app, 90, 12));
    assert!(!restored.contains("Copied 4 lines"));
    assert!(restored.contains("c copy"));
    assert!(restored.contains("Esc/q close"));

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
    let footer_row = scroll_screen
        .lines()
        .find(|line| line.contains("Copied 30 lines"))
        .expect("footer row");
    assert!(footer_row.contains("..."));
    assert!(footer_row.contains("1-6/30"));
    assert!(
        footer_row.find("...").expect("ellipsis") + 3
            < footer_row.find("1-6/30").expect("scroll indicator"),
        "truncated notice and scroll indicator must not overlap: {footer_row:?}"
    );
}

#[tokio::test]
async fn custom_command_prefix_propagates_to_hints_palette_model_notice_inspector_and_plugin_view()
{
    let mut cfg = TuiConfig::default();
    cfg.input.triggers.command = ':';
    cfg.layout
        .slots
        .push(crate::style::config::LayoutSlot::Hints);

    let mut manifest = ox_core::plugin::PluginManifest::new("ox-stats", "0.1.0");
    manifest.commands.push(ox_protocol::plugin::PluginCommand {
        name: "stats".into(),
        description: "Show usage stats".into(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    });
    let plugin = std::sync::Arc::new(
        ox_core::test_support::ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect stats plugin"),
    );

    let parent_wire: std::sync::Arc<dyn ox_core::client::Wire> =
        std::sync::Arc::new(ox_core::test_support::ScriptedWire::from_turns([]));
    let default_target = ox_core::subagent::ResolvedModelTarget {
        wire: std::sync::Arc::clone(&parent_wire),
        model: TEST_MODEL.to_owned(),
        provider: None,
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    let empty_resolver = std::sync::Arc::new(ox_core::subagent::ConfigModelResolver::new(
        parent_wire,
        None,
        default_target,
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
        ox_core::catalog::ModelCatalog::default(),
    ));
    let mut app = App::new(TEST_MODEL)
        .with_tui_config(cfg)
        .with_plugins(vec![plugin])
        .with_model_resolver(empty_resolver);

    let main_screen = buffer_snapshot(&render_buffer(&app, 100, 16));
    assert!(
        main_screen.contains(":help") && !main_screen.contains("/help commands"),
        "welcome screen hints must use configured command prefix:\n{main_screen}"
    );

    app.open_palette();
    let palette_screen = buffer_snapshot(&render_buffer(&app, 100, 18));
    assert!(
        palette_screen.contains(":clear") && !palette_screen.contains("/clear"),
        "command palette must use configured command prefix:\n{palette_screen}"
    );
    _ = app.handle_key(key(KeyCode::Esc));

    app.set_input(":model".into());
    _ = app.handle_key(key(KeyCode::Enter));
    let model_notice = app
        .notices()
        .get(crate::app::MODEL_SWITCH_NOTICE_KEY)
        .expect("empty model picker warning");
    assert!(
        model_notice.message.contains("use :model <name>"),
        "empty model picker warning must use configured command prefix: {:?}",
        model_notice.message
    );

    app.set_input(":plugin".into());
    _ = app.handle_key(key(KeyCode::Enter));
    _ = app.handle_key(key(KeyCode::Enter));
    let inspector_screen = buffer_snapshot(&render_buffer(&app, 100, 18));
    assert!(
        inspector_screen.contains("Commands (1): :stats"),
        "plugin inspector must use configured command prefix:\n{inspector_screen}"
    );
    _ = app.handle_key(key(KeyCode::Esc));

    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_multi_tab_view(),
        "30d".into(),
        (120, 12),
    );
    let pv_screen = buffer_snapshot(&render_buffer(&app, 120, 12));
    assert!(
        pv_screen.contains(":stats"),
        "plugin view footer must use configured command prefix:\n{pv_screen}"
    );
}

#[test]
fn render_plugin_view_body_hit_regions_clip_with_scroll_and_preserve_drag_selection() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-plugin-stats".into(),
        "stats".into(),
        sample_interactive_body_view(),
        "30d".into(),
        (80, 13),
    );

    // Height 13 in narrow_fullscreen => statusline(1) + DockFrame border(2) + inner(10):
    // header(1, row 1) + top_div(1, row 2) + body(6, rows 3..9) + bottom_div(1) + footer(1).
    // DockFrame left border+pad(2) + body pad(1) => body starts at col 3.
    _ = render_buffer(&app, 80, 13);
    {
        let hits = app.hit_map().borrow();
        assert_eq!(
            hits.hit_test(3, 3),
            Some(HitTarget::PluginViewBodyRegion(0))
        );
        assert_eq!(
            hits.hit_test(8, 3),
            Some(HitTarget::PluginViewBodyRegion(0))
        );
        assert_eq!(
            hits.hit_test(9, 3),
            Some(HitTarget::DockPane(crate::app::DockSlot::Bottom))
        );
        assert_eq!(
            hits.hit_test(3, 4),
            Some(HitTarget::PluginViewBodyRegion(1))
        );
        assert_eq!(
            hits.hit_test(3, 6),
            Some(HitTarget::PluginViewBodyRegion(1))
        );
        assert_eq!(
            hits.hit_test(3, 8),
            Some(HitTarget::PluginViewBodyRegion(2))
        );
        assert_eq!(
            hits.hit_test_matching(3, 8, |t| matches!(t, HitTarget::PluginViewBodyRegion(3))),
            None
        );
    }

    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 3,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 8,
            row: 3,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 8,
            row: 3,
            modifiers: KeyModifiers::NONE,
        }),
        Some(AppAction::CopyToClipboard("Row 00".into()))
    );

    if let Some(state) = app.plugin_view() {
        state.scroll.set_offset(2);
    }
    _ = render_buffer(&app, 80, 13);
    {
        let hits = app.hit_map().borrow();
        assert_eq!(
            hits.hit_test(3, 3),
            Some(HitTarget::PluginViewBodyRegion(1))
        );
        assert_eq!(
            hits.hit_test(3, 4),
            Some(HitTarget::PluginViewBodyRegion(1))
        );
        assert_eq!(
            hits.hit_test(3, 5),
            Some(HitTarget::DockPane(crate::app::DockSlot::Bottom))
        );
        assert_eq!(
            hits.hit_test(3, 6),
            Some(HitTarget::PluginViewBodyRegion(2))
        );
        assert_eq!(
            hits.hit_test(3, 8),
            Some(HitTarget::PluginViewBodyRegion(2))
        );
    }
}

#[test]
fn render_plugin_view_body_hit_regions_dispatch_reinvoke_inspect_and_slash_command() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-plugin-stats".into(),
        "stats".into(),
        sample_interactive_body_view(),
        "30d".into(),
        (80, 13),
    );
    _ = render_buffer(&app, 80, 13);

    assert_eq!(
        click_cell(&mut app, 4, 3),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-plugin-stats".into(),
            command: "stats".into(),
            args: "30d --sort cost".into(),
        })
    );

    assert_eq!(click_cell(&mut app, 4, 4), None);
    assert_eq!(
        app.fullscreen_notice().map(|n| n.message.as_str()),
        Some("2026-04-15: 12.4k tokens · $0.42")
    );
    let notice_screen = buffer_snapshot(&render_buffer(&app, 80, 13));
    assert!(
        notice_screen.contains("2026-04-15: 12.4k tokens"),
        "expected inspect notice in footer:\n{notice_screen}"
    );

    assert_eq!(click_cell(&mut app, 32, 4), None);
    assert!(app.fullscreen_notice().is_none());

    if let Some(state) = app.plugin_view() {
        state.scroll.set_offset(2);
    }
    _ = render_buffer(&app, 80, 13);
    assert_eq!(click_cell(&mut app, 4, 6), None);
    assert_eq!(
        app.fullscreen_notice().map(|n| n.message.as_str()),
        Some("Bottom clipped notice")
    );
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert!(app.fullscreen_notice().is_none());

    if let Some(state) = app.plugin_view() {
        state.scroll.set_offset(4);
    }
    _ = render_buffer(&app, 80, 13);
    assert_eq!(
        app.hit_map().borrow().hit_test(3, 8),
        Some(HitTarget::PluginViewBodyRegion(3))
    );

    assert_eq!(click_cell(&mut app, 3, 8), None);
    assert!(!app.is_plugin_view_open());
    assert!(
        app.overlay().is_some(),
        "clicking allowlisted /effort region should open effort overlay"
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

fn sample_interactive_body_view() -> CachedPluginView {
    let lines: Vec<String> = (0..12).map(|i| format!("Row {i:02} body text")).collect();
    CachedPluginView::from_value(json!({
        "title": "Interactive",
        "lines": lines,
        "regions": [
            {
                "row": 0,
                "col": 0,
                "width": 6,
                "height": 1,
                "action": { "type": "reinvoke", "args": "30d --sort cost" },
            },
            {
                "row": 1,
                "col": 0,
                "width": 6,
                "height": 3,
                "action": {
                    "type": "inspect",
                    "title": "2026-04-15",
                    "content": "12.4k tokens · $0.42",
                },
            },
            {
                "row": 5,
                "col": 0,
                "width": 6,
                "height": 3,
                "action": {
                    "type": "inspect",
                    "content": "Bottom clipped notice",
                },
            },
            {
                "row": 9,
                "col": 0,
                "width": 6,
                "height": 1,
                "action": { "type": "slash_command", "command": "/effort" },
            },
        ],
    }))
    .expect("valid view with body regions")
}

fn click_cell(app: &mut App, column: u16, row: u16) -> Option<AppAction> {
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}
