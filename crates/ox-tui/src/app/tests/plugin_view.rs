use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ox_core::message::Message;
use ox_core::test_support::TEST_MODEL;
use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::app::{App, AppAction, FullscreenMode, PluginViewState};
use crate::notices::NoticeSeverity;
use crate::render::hit_map::{HitMap, HitTarget, PluginViewFooterAction};
use crate::render::plugin_view_types::{CachedPluginView, CachedViewTab, ViewFilter};
use crate::test_support::{ctrl, key};

#[test]
fn open_plugin_view_updates_in_place_preserving_clamped_tab_and_resetting_scroll() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 3),
        "week".into(),
        (104, 25),
    );
    assert_eq!(plugin_state(&app).active_tab, 0);
    assert_eq!(plugin_state(&app).scroll.offset(), 0);
    assert_eq!(plugin_state(&app).generation, 1);

    app.handle_key(key('3'));
    app.handle_key(key('j'));
    app.handle_key(key('j'));
    assert_eq!(plugin_state(&app).active_tab, 2);
    assert_eq!(plugin_state(&app).scroll.offset(), 2);

    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("all"), 2),
        "all".into(),
        (104, 25),
    );
    let state = plugin_state(&app);
    assert_eq!(state.active_tab, 1);
    assert_eq!(state.scroll.offset(), 0);
    assert_eq!(state.generation, 2);
    assert_eq!(state.view.active_filter.as_deref(), Some("all"));

    app.open_plugin_view(
        "ox-other".into(),
        "other".into(),
        sample_view(None, 3),
        String::new(),
        (104, 25),
    );
    assert_eq!(plugin_state(&app).active_tab, 0);
    assert_eq!(plugin_state(&app).plugin_name, "ox-other");
}

#[test]
fn open_plugin_view_ignores_empty_tabs() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        CachedPluginView::default(),
        String::new(),
        (104, 25),
    );
    assert!(!app.is_plugin_view_open());
    assert!(app.plugin_view().is_none());
}

#[test]
fn resize_refresh_preserves_tab_and_clamped_scroll_and_drops_stale_generations() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 3),
        "week".into(),
        (104, 25),
    );
    _ = plugin_state(&app).scroll.record_viewport(10, 10);
    app.handle_key(key('2'));
    app.handle_key(key('j'));
    app.handle_key(key('j'));
    app.handle_key(key('j'));
    assert_eq!(plugin_state(&app).active_tab, 1);
    assert_eq!(plugin_state(&app).scroll.offset(), 3);

    let (_, _, _, gen_a) = app
        .begin_plugin_view_resize((90, 22))
        .expect("first resize should reserve a generation");
    let (_, _, _, gen_b) = app
        .begin_plugin_view_resize((80, 20))
        .expect("overlapping resize should reserve a newer generation");
    assert!(gen_b > gen_a);

    assert!(!app.apply_plugin_view_resize(
        "ox-stats",
        "stats",
        sample_view(Some("week"), 3),
        "week".into(),
        (90, 22),
        gen_a,
    ));
    assert_eq!(plugin_state(&app).rendered_viewport, (104, 25));

    assert!(app.apply_plugin_view_resize(
        "ox-stats",
        "stats",
        sample_view(Some("week"), 3),
        "week".into(),
        (80, 20),
        gen_b,
    ));
    let state = plugin_state(&app);
    assert_eq!(state.active_tab, 1);
    assert_eq!(state.scroll.offset(), 3);
    assert_eq!(state.rendered_viewport, (80, 20));
    assert_eq!(state.generation, gen_b);

    let (_, _, _, gen_before_close) = app
        .begin_plugin_view_resize((70, 18))
        .expect("resize before close should reserve a generation");
    app.handle_key(key('q'));
    assert!(!app.is_plugin_view_open());
    assert!(app.plugin_view().is_none());

    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("all"), 3),
        "all".into(),
        (104, 25),
    );
    assert!(plugin_state(&app).generation > gen_before_close);
    assert!(!app.apply_plugin_view_resize(
        "ox-stats",
        "stats",
        sample_view(Some("week"), 3),
        "week".into(),
        (70, 18),
        gen_before_close,
    ));
    assert_eq!(
        plugin_state(&app).view.active_filter.as_deref(),
        Some("all")
    );
}

#[test]
fn resize_round_trip_a_to_b_to_a_drops_delayed_b_response_and_refreshes_a() {
    let mut app = App::new(TEST_MODEL);
    let viewport_a = (104, 25);
    let viewport_b = (80, 20);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 3),
        "week".into(),
        viewport_a,
    );

    let (_, _, _, gen_b) = app
        .begin_plugin_view_resize(viewport_b)
        .expect("resize A -> B should schedule a refresh");
    assert_eq!(plugin_state(&app).requested_viewport, Some(viewport_b));
    assert!(
        app.begin_plugin_view_resize(viewport_b).is_none(),
        "duplicate resize to in-flight viewport B should be deduplicated"
    );

    let (_, _, _, gen_a) = app
        .begin_plugin_view_resize(viewport_a)
        .expect("resize B -> A before B settles must schedule a follow-up refresh");
    assert!(gen_a > gen_b);
    assert_eq!(plugin_state(&app).requested_viewport, Some(viewport_a));

    assert!(
        !app.apply_plugin_view_resize(
            "ox-stats",
            "stats",
            sample_view(Some("today"), 3),
            "today".into(),
            viewport_b,
            gen_b,
        ),
        "delayed response for B must be rejected after resizing back to A"
    );
    assert_eq!(plugin_state(&app).rendered_viewport, viewport_a);
    assert_eq!(plugin_state(&app).requested_viewport, Some(viewport_a));

    assert!(app.apply_plugin_view_resize(
        "ox-stats",
        "stats",
        sample_view(Some("week"), 3),
        "week".into(),
        viewport_a,
        gen_a,
    ));
    assert_eq!(plugin_state(&app).rendered_viewport, viewport_a);
    assert_eq!(plugin_state(&app).requested_viewport, None);
    assert!(app.begin_plugin_view_resize(viewport_a).is_none());
}

#[test]
fn tab_navigation_keys_cycle_wrap_jump_and_reset_scroll() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 3),
        "week".into(),
        (104, 25),
    );

    app.handle_key(key('j'));
    assert_eq!(plugin_state(&app).scroll.offset(), 1);

    app.handle_key(key(KeyCode::Tab));
    assert_eq!(plugin_state(&app).active_tab, 1);
    assert_eq!(plugin_state(&app).scroll.offset(), 0);

    app.handle_key(key('l'));
    assert_eq!(plugin_state(&app).active_tab, 2);

    app.handle_key(key(KeyCode::Right));
    assert_eq!(plugin_state(&app).active_tab, 0);

    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(plugin_state(&app).active_tab, 2);

    app.handle_key(key('h'));
    assert_eq!(plugin_state(&app).active_tab, 1);

    app.handle_key(key(KeyCode::Left));
    assert_eq!(plugin_state(&app).active_tab, 0);

    app.handle_key(key('3'));
    assert_eq!(plugin_state(&app).active_tab, 2);
    app.handle_key(key('9'));
    assert_eq!(plugin_state(&app).active_tab, 2);
    app.handle_key(key('1'));
    assert_eq!(plugin_state(&app).active_tab, 0);
}

#[test]
fn filter_cycling_and_refresh_emit_invoke_plugin_command_only_when_allowed() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 3),
        "week".into(),
        (104, 25),
    );

    assert_eq!(
        app.handle_key(key('t')),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "all".into(),
        })
    );
    assert_eq!(
        app.handle_key(key(']')),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "all".into(),
        })
    );
    assert_eq!(
        app.handle_key(key('[')),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "day".into(),
        })
    );
    assert_eq!(
        app.handle_key(key('r')),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
        })
    );

    app.handle_key(key('3'));
    assert_eq!(app.handle_key(key('t')), None);
    assert_eq!(app.handle_key(key(']')), None);
    assert_eq!(app.handle_key(key('[')), None);
    assert_eq!(
        app.handle_key(key('r')),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
        })
    );
}

#[test]
fn scrolling_and_close_keys_update_state_cleanly() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );

    _ = plugin_state(&app).scroll.record_viewport(12, 20);

    app.handle_key(key('j'));
    assert_eq!(plugin_state(&app).scroll.offset(), 1);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(plugin_state(&app).scroll.offset(), 2);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(plugin_state(&app).scroll.offset(), 12);
    app.handle_key(key(KeyCode::End));
    assert_eq!(plugin_state(&app).scroll.offset(), 20);
    app.handle_key(key('k'));
    assert_eq!(plugin_state(&app).scroll.offset(), 19);
    app.handle_key(key(KeyCode::Up));
    assert_eq!(plugin_state(&app).scroll.offset(), 18);
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(plugin_state(&app).scroll.offset(), 8);
    app.handle_key(key(KeyCode::Home));
    assert_eq!(plugin_state(&app).scroll.offset(), 0);

    assert_eq!(app.handle_key(key('q')), None);
    assert!(!app.is_plugin_view_open());
    assert!(app.plugin_view().is_none());

    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(!app.is_plugin_view_open());
    assert!(app.plugin_view().is_none());

    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );
    assert_eq!(app.handle_key(ctrl('c')), None);
    assert!(!app.is_plugin_view_open());
    assert!(app.plugin_view().is_none());
}

#[test]
fn mouse_clicks_and_wheel_dispatch_tabs_filters_footer_and_scroll() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 3),
        "week".into(),
        (104, 25),
    );
    _ = plugin_state(&app).scroll.record_viewport(10, 15);

    let mut hits = HitMap::default();
    hits.push(
        Rect::new(0, 0, 104, 25),
        HitTarget::DockPane(crate::app::DockSlot::Bottom),
    );
    hits.push(Rect::new(0, 0, 10, 1), HitTarget::PluginViewTab(0));
    hits.push(Rect::new(11, 0, 10, 1), HitTarget::PluginViewTab(1));
    hits.push(Rect::new(50, 0, 4, 1), HitTarget::PluginViewFilter(0));
    hits.push(
        Rect::new(0, 20, 8, 1),
        HitTarget::PluginViewAction(PluginViewFooterAction::CycleFilter),
    );
    hits.push(
        Rect::new(10, 20, 6, 1),
        HitTarget::PluginViewAction(PluginViewFooterAction::Copy),
    );
    hits.push(
        Rect::new(18, 20, 9, 1),
        HitTarget::PluginViewAction(PluginViewFooterAction::Refresh),
    );
    hits.push(
        Rect::new(29, 20, 9, 1),
        HitTarget::PluginViewAction(PluginViewFooterAction::Close),
    );
    app.set_hit_map(hits);

    assert_eq!(app.handle_mouse(mouse_scroll(false)), None);
    assert_eq!(plugin_state(&app).scroll.offset(), 3);
    assert_eq!(app.handle_mouse(mouse_scroll(true)), None);
    assert_eq!(plugin_state(&app).scroll.offset(), 0);

    assert_eq!(mouse_click(&mut app, 12, 0), None);
    assert_eq!(plugin_state(&app).active_tab, 1);

    assert_eq!(
        mouse_click(&mut app, 51, 0),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "day".into(),
        })
    );

    assert_eq!(
        mouse_click(&mut app, 2, 20),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "all".into(),
        })
    );
    assert_eq!(
        mouse_click(&mut app, 12, 20),
        Some(AppAction::CopyToClipboard(
            plugin_state(&app).copy_text().expect("copyable tab text")
        ))
    );
    assert_eq!(
        mouse_click(&mut app, 20, 20),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
        })
    );
    assert_eq!(mouse_click(&mut app, 30, 20), None);
    assert!(!app.is_plugin_view_open());
    assert!(app.plugin_view().is_none());
}

#[test]
fn copy_keys_dispatch_active_tab_and_clear_transient_fullscreen_notice_on_input() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );

    let tab0_text = plugin_state(&app).copy_text().expect("tab 0 text");
    assert_eq!(
        app.handle_key(key('c')),
        Some(AppAction::CopyToClipboard(tab0_text.clone()))
    );
    assert_eq!(
        app.handle_key(key('y')),
        Some(AppAction::CopyToClipboard(tab0_text))
    );

    let now = Instant::now();
    app.set_fullscreen_notice_at(
        NoticeSeverity::Info,
        "Copied 1 line (10 bytes) to clipboard",
        Duration::from_secs(4),
        now,
    );
    assert!(app.fullscreen_notice().is_some());
    assert_eq!(app.next_notice_expiry(), Some(now + Duration::from_secs(4)));

    // Subsequent key press clears the transient fullscreen notice before dispatching.
    assert_eq!(app.handle_key(key(KeyCode::Tab)), None);
    assert!(app.fullscreen_notice().is_none());
    let tab1_text = plugin_state(&app).copy_text().expect("tab 1 text");
    assert_eq!(
        app.handle_key(key('c')),
        Some(AppAction::CopyToClipboard(tab1_text))
    );

    // Expiry clears the transient fullscreen notice.
    app.set_fullscreen_notice_at(
        NoticeSeverity::Warn,
        "Copied large payload",
        Duration::from_secs(4),
        now,
    );
    assert!(!app.prune_expired_notices(now + Duration::from_secs(3)));
    assert!(app.fullscreen_notice().is_some());
    assert!(app.prune_expired_notices(now + Duration::from_secs(4)));
    assert!(app.fullscreen_notice().is_none());

    let mut switch_app = App::new(TEST_MODEL).with_messages(vec![Message::user("hello")]);
    switch_app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );
    switch_app.set_fullscreen_notice_at(
        NoticeSeverity::Info,
        "Copied 2 lines (12 bytes) to clipboard",
        Duration::from_secs(4),
        now,
    );
    assert_eq!(switch_app.handle_key(ctrl('c')), None);
    assert!(!switch_app.is_plugin_view_open());
    assert!(switch_app.plugin_view().is_none());
    assert!(switch_app.fullscreen_notice().is_none());

    switch_app.set_input("/rewind".into());
    assert_eq!(switch_app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        switch_app.fullscreen(),
        Some(FullscreenMode::Rewind(_))
    ));
    assert!(switch_app.fullscreen_notice().is_none());
}

#[test]
fn open_plugin_view_preserves_active_permission_overlay() {
    let mut app = App::new(TEST_MODEL);
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "bash",
        serde_json::json!({ "command": "rm -rf /tmp/x" }),
        Some("dangerous".into()),
        tx,
    ));
    assert!(app.active_permission_prompt().is_some());
    assert!(app.overlay().is_some());

    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );
    assert!(
        !app.is_plugin_view_open() && app.plugin_view().is_none(),
        "open_plugin_view must not bury an active permission prompt behind a docked plugin view"
    );
    assert!(app.active_permission_prompt().is_some());
    assert!(app.overlay().is_some());

    assert_eq!(app.handle_key(key('y')), None);
    assert!(app.active_permission_prompt().is_none());
    assert!(app.overlay().is_none());
    assert_eq!(
        rx.try_recv().expect("permission decision sent"),
        ox_core::hooks::PermissionDecision::Allow
    );
}

#[test]
fn permission_request_overlays_active_plugin_view() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );
    assert!(app.is_plugin_view_open());

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "bash",
        serde_json::json!({ "command": "rm -rf /tmp/x" }),
        Some("dangerous".into()),
        tx,
    ));
    assert!(app.is_plugin_view_open());
    assert!(app.active_permission_prompt().is_some());
    assert!(app.overlay().is_some());

    assert_eq!(app.handle_key(key('y')), None);
    assert!(app.active_permission_prompt().is_none());
    assert!(app.overlay().is_none());
    assert_eq!(
        rx.try_recv().expect("permission decision sent"),
        ox_core::hooks::PermissionDecision::Allow
    );
}

#[test]
fn open_plugin_view_preserves_queued_permission_behind_existing_overlay() {
    let mut app = App::new(TEST_MODEL);
    app.open_palette();
    assert!(app.overlay().is_some());

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "bash",
        serde_json::json!({ "command": "rm -rf /tmp/x" }),
        Some("dangerous".into()),
        tx,
    ));
    assert!(app.active_permission_prompt().is_none());

    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );
    assert!(
        !app.is_plugin_view_open() && app.plugin_view().is_none(),
        "open_plugin_view must not preempt queued permissions or clear their blocking overlay"
    );
    assert!(app.overlay().is_some());

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(
        app.active_permission_prompt().is_some(),
        "dismissing the blocking overlay must promote the queued permission"
    );
    assert_eq!(app.handle_key(key('y')), None);
    assert_eq!(
        rx.try_recv().expect("permission decision sent"),
        ox_core::hooks::PermissionDecision::Allow
    );
}

#[test]
fn closing_fullscreen_promotes_queued_permission() {
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        sample_view(Some("week"), 2),
        "week".into(),
        (104, 25),
    );

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    app.permissions
        .queued
        .push_back(crate::permissions::PendingPermissionRequest::new(
            "bash",
            serde_json::json!({ "command": "echo ok" }),
            None,
            tx,
        ));
    assert!(app.active_permission_prompt().is_none());
    assert!(app.is_plugin_view_open());

    assert_eq!(app.handle_key(key('q')), None);
    assert!(!app.is_plugin_view_open());
    assert!(
        app.active_permission_prompt().is_some(),
        "closing fullscreen must promote any queued permission"
    );
    assert_eq!(app.handle_key(key('y')), None);
    assert_eq!(
        rx.try_recv().expect("permission decision sent"),
        ox_core::hooks::PermissionDecision::Allow
    );
}

fn sample_view(active_filter: Option<&str>, tab_count: usize) -> CachedPluginView {
    let tabs = (0..tab_count)
        .map(|idx| CachedViewTab {
            id: format!("tab-{idx}"),
            label: match idx {
                0 => "Overview".into(),
                1 => "Models".into(),
                2 => "Context".into(),
                _ => format!("Tab {idx}"),
            },
            scope_label: if idx == 2 {
                Some("Current session".into())
            } else {
                Some("Last 7 days".into())
            },
            filterable: idx < 2,
            lines: (0..20)
                .map(|line_idx| Line::raw(format!("Tab {idx} line {line_idx}")))
                .collect(),
            regions: Vec::new(),
        })
        .collect();

    CachedPluginView {
        title: "Usage & Context".into(),
        subtitle: None,
        filters: vec![
            ViewFilter {
                id: "day".into(),
                label: "24h".into(),
                args: "day".into(),
            },
            ViewFilter {
                id: "week".into(),
                label: "7d".into(),
                args: "week".into(),
            },
            ViewFilter {
                id: "all".into(),
                label: "All".into(),
                args: "all".into(),
            },
        ],
        active_filter: active_filter.map(str::to_owned),
        footer: None,
        tabs,
        single_tab_shorthand: false,
    }
}

fn plugin_state(app: &App) -> &PluginViewState {
    app.plugin_view().expect("expected open PluginView")
}

fn mouse_click(app: &mut App, col: u16, row: u16) -> Option<AppAction> {
    assert_eq!(
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        None
    );
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn mouse_scroll(up: bool) -> MouseEvent {
    MouseEvent {
        kind: if up {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        },
        column: 10,
        row: 5,
        modifiers: KeyModifiers::NONE,
    }
}
