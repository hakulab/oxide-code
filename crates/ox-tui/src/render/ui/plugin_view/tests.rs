use std::fmt::Display;

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use insta::assert_snapshot;
use ox_core::plugin::{
    BarItem, ColumnAlign, HeatmapDay, KpiItem, MeterSegment, MeterStatus, MeterTone, NoticeTone,
    PluginView, TableColumn, ViewBlock, ViewFilter, ViewTab,
};
use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;

use crate::app::{App, AppAction, FullscreenMode};
use crate::render::hit_map::{HitTarget, PluginViewFooterAction};
use crate::render::ui::render;
use crate::style::config::{
    TuiConfig, TuiConfigPatch, load_builtin_tui_preset, resolve_tui_config,
};
use crate::style::theme::Theme;
use crate::test_support::{buffer_snapshot, key};

fn render_buffer(app: &App, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(app, frame))
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

fn render_snapshot(app: &App, width: u16, height: u16) -> String {
    buffer_snapshot(&render_buffer(app, width, height))
}

fn snapshot_matrix<L: Display>(sections: impl IntoIterator<Item = (L, String)>) -> String {
    sections
        .into_iter()
        .map(|(label, screen)| format!("=== {label} ===\n{screen}"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn config_for_preset(preset: &str) -> TuiConfig {
    let patch = load_builtin_tui_preset(preset).expect("load builtin preset");
    resolve_tui_config(None, Some(&patch), &TuiConfigPatch::default())
}

fn sample_heatmap_days(week_count: usize) -> Vec<HeatmapDay> {
    let mut days = Vec::with_capacity(week_count * 7);
    let start_day = 1u32;
    let total = week_count * 7;
    for offset in 0..total {
        let day_num = start_day + u32::try_from(offset).expect("small offset");
        let (month, dom) = if day_num <= 31 {
            (10, day_num)
        } else if day_num <= 61 {
            (11, day_num - 31)
        } else if day_num <= 92 {
            (12, day_num - 61)
        } else {
            (12, 31)
        };
        let level = u8::try_from((offset * 3 + offset / 7) % 5).expect("level 0..=4");
        days.push(HeatmapDay {
            date: format!("2026-{month:02}-{dom:02}"),
            value: u64::from(level) * 4_500,
            level,
        });
    }
    days
}

fn sample_stats_view() -> PluginView {
    PluginView {
        title: "Usage & Context".into(),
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
                id: "month".into(),
                label: "30d".into(),
                args: "month".into(),
            },
            ViewFilter {
                id: "all".into(),
                label: "All".into(),
                args: "all".into(),
            },
        ],
        active_filter: Some("week".into()),
        tabs: vec![overview_tab(), models_tab(), context_tab()],
    }
}

fn overview_tab() -> ViewTab {
    ViewTab {
        id: "overview".into(),
        label: "Overview".into(),
        scope_label: Some("Last 7 days".into()),
        filterable: true,
        blocks: vec![
            ViewBlock::KpiStrip {
                items: vec![
                    KpiItem {
                        label: "Turns".into(),
                        value: "148".into(),
                        detail: Some("+14% vs prev".into()),
                    },
                    KpiItem {
                        label: "Tokens".into(),
                        value: "1.82M".into(),
                        detail: Some("68% cached".into()),
                    },
                    KpiItem {
                        label: "Sessions".into(),
                        value: "19".into(),
                        detail: Some("7.8 turns/session".into()),
                    },
                    KpiItem {
                        label: "Est. Cost".into(),
                        value: "$4.20".into(),
                        detail: Some("$0.03/turn".into()),
                    },
                ],
            },
            ViewBlock::Heatmap {
                title: "Activity".into(),
                subtitle: Some("10 weeks".into()),
                days: sample_heatmap_days(10),
                metric_label: "tokens".into(),
            },
            ViewBlock::BarList {
                title: "Top Models".into(),
                items: vec![
                    BarItem {
                        label: TEST_MODEL.into(),
                        value_label: "1.24M".into(),
                        share: 0.68,
                        detail: Some("68%".into()),
                    },
                    BarItem {
                        label: TEST_MODEL_ALT.into(),
                        value_label: "580k".into(),
                        share: 0.32,
                        detail: Some("32%".into()),
                    },
                ],
            },
        ],
    }
}

fn models_tab() -> ViewTab {
    ViewTab {
        id: "models".into(),
        label: "Models".into(),
        scope_label: Some("Last 7 days".into()),
        filterable: true,
        blocks: vec![ViewBlock::Table {
            title: Some("Model Breakdown".into()),
            columns: vec![
                TableColumn {
                    header: "Model".into(),
                    align: ColumnAlign::Left,
                    priority: 0,
                },
                TableColumn {
                    header: "Turns".into(),
                    align: ColumnAlign::Right,
                    priority: 1,
                },
                TableColumn {
                    header: "Tokens".into(),
                    align: ColumnAlign::Right,
                    priority: 1,
                },
                TableColumn {
                    header: "Cache Hit".into(),
                    align: ColumnAlign::Right,
                    priority: 2,
                },
                TableColumn {
                    header: "Avg Latency".into(),
                    align: ColumnAlign::Right,
                    priority: 3,
                },
            ],
            rows: vec![
                vec![
                    TEST_MODEL.into(),
                    "98".into(),
                    "1.24M".into(),
                    "71%".into(),
                    "1.4s".into(),
                ],
                vec![
                    TEST_MODEL_ALT.into(),
                    "50".into(),
                    "580k".into(),
                    "62%".into(),
                    "0.9s".into(),
                ],
            ],
            footer: Some(vec![
                "Total".into(),
                "148".into(),
                "1.82M".into(),
                "68%".into(),
                "1.2s".into(),
            ]),
        }],
    }
}

fn context_tab() -> ViewTab {
    ViewTab {
        id: "context".into(),
        label: "Context".into(),
        scope_label: Some("Current session".into()),
        filterable: false,
        blocks: vec![
            ViewBlock::Meter {
                title: "Context Window".into(),
                subtitle: Some(format!("{TEST_MODEL} (200k limit)")),
                total: 200_000,
                used: 124_000,
                unit: "tokens".into(),
                threshold_pct: Some(85.0),
                status: MeterStatus::Caution,
                segments: vec![
                    MeterSegment {
                        label: "System".into(),
                        value: 8_000,
                        detail: Some("instructions".into()),
                        tone: MeterTone::Muted,
                    },
                    MeterSegment {
                        label: "Tool schemas".into(),
                        value: 16_000,
                        detail: Some("12 tools".into()),
                        tone: MeterTone::Primary,
                    },
                    MeterSegment {
                        label: "Messages".into(),
                        value: 76_000,
                        detail: Some("24 turns".into()),
                        tone: MeterTone::Accent,
                    },
                    MeterSegment {
                        label: "Tool output".into(),
                        value: 24_000,
                        detail: Some("compactable".into()),
                        tone: MeterTone::Warning,
                    },
                ],
            },
            ViewBlock::Notice {
                tone: NoticeTone::Tip,
                text: "Run /compact to summarize older turns before hitting the 85% auto-compact threshold.".into(),
            },
        ],
    }
}

fn app_with_view(preset: &str, tab: usize) -> App {
    let mut app = App::new(TEST_MODEL).with_tui_config(config_for_preset(preset));
    app.open_plugin_view("ox-stats".into(), "stats".into(), sample_stats_view());
    if tab > 0 {
        app.handle_key(key(char::from(b'1' + u8::try_from(tab).expect("tab"))));
    }
    app
}

#[test]
fn render_plugin_view_overview_responsive_breakpoints_default_and_ascii() {
    let default_app = app_with_view("default", 0);
    let ascii_app = app_with_view("ascii", 0);

    let sections = [
        ("default_120x34", render_snapshot(&default_app, 120, 34)),
        ("default_104x28", render_snapshot(&default_app, 104, 28)),
        ("default_84x26", render_snapshot(&default_app, 84, 26)),
        ("default_72x26", render_snapshot(&default_app, 72, 26)),
        ("ascii_120x34", render_snapshot(&ascii_app, 120, 34)),
        ("ascii_72x26", render_snapshot(&ascii_app, 72, 26)),
    ];

    for (label, screen) in &sections {
        if label.starts_with("ascii_") {
            assert!(
                screen.is_ascii(),
                "{label} must contain only 7-bit ASCII characters:\n{screen}"
            );
        }
    }

    assert_snapshot!(snapshot_matrix(sections));
}

#[test]
fn render_plugin_view_models_table_drops_columns_by_priority_across_breakpoints() {
    let app = app_with_view("default", 1);

    let wide = render_snapshot(&app, 120, 26);
    let medium = render_snapshot(&app, 84, 26);
    let narrow = render_snapshot(&app, 72, 26);

    assert!(wide.contains("Avg Latency"));
    assert!(wide.contains("Cache Hit"));
    assert!(!medium.contains("Avg Latency"));
    assert!(medium.contains("Cache Hit"));
    assert!(!narrow.contains("Cache Hit"));
    assert!(narrow.contains("Turns"));
    assert!(narrow.contains("Tokens"));

    assert_snapshot!(snapshot_matrix([
        ("wide_120x26", wide),
        ("medium_84x26", medium),
        ("narrow_72x26", narrow),
    ]));
}

#[test]
fn render_plugin_view_context_meter_and_notice_across_presets() {
    let default_app = app_with_view("default", 2);
    let ascii_app = app_with_view("ascii", 2);
    let nerd_app = app_with_view("nerd", 2);

    let default_screen = render_snapshot(&default_app, 104, 28);
    let ascii_screen = render_snapshot(&ascii_app, 104, 28);
    let nerd_screen = render_snapshot(&nerd_app, 104, 28);

    assert!(default_screen.contains("[Caution]"));
    assert!(default_screen.contains('▾'));
    assert!(default_screen.contains("Current session"));
    assert!(ascii_screen.is_ascii());
    assert!(ascii_screen.contains("[Caution]"));
    assert!(ascii_screen.contains("auto-compact 85% v"));
    assert!(nerd_screen.contains('\u{f0eb}'));

    assert_snapshot!(snapshot_matrix([
        ("default_104x28", default_screen),
        ("ascii_104x28", ascii_screen),
    ]));
}

#[test]
fn render_plugin_view_works_across_all_builtin_themes_and_meter_statuses() {
    let statuses = [
        (MeterStatus::Healthy, "Healthy"),
        (MeterStatus::Caution, "Caution"),
        (MeterStatus::NearLimit, "Near limit"),
    ];

    for theme_name in Theme::builtin_names() {
        let theme = Theme::by_name(theme_name).expect("builtin theme");
        for (status, expected_label) in statuses {
            let mut app = App::new(TEST_MODEL).with_theme(theme.clone());
            app.open_plugin_view(
                "ox-stats".into(),
                "stats".into(),
                PluginView {
                    title: "Status Check".into(),
                    filters: Vec::new(),
                    active_filter: None,
                    tabs: vec![ViewTab {
                        id: "ctx".into(),
                        label: "Context".into(),
                        scope_label: None,
                        filterable: false,
                        blocks: vec![ViewBlock::Meter {
                            title: "Budget".into(),
                            subtitle: None,
                            total: 100,
                            used: 80,
                            unit: "tokens".into(),
                            threshold_pct: Some(85.0),
                            status,
                            segments: Vec::new(),
                        }],
                    }],
                },
            );

            let rendered = render_snapshot(&app, 90, 16);
            assert!(
                rendered.contains(expected_label),
                "theme={theme_name} status={status:?} missing `{expected_label}`:\n{rendered}"
            );
        }
    }
}

#[test]
fn render_plugin_view_registers_clickable_tabs_filters_and_footer_actions() {
    let mut app = app_with_view("default", 0);
    _ = render_buffer(&app, 120, 34);

    let find_target = |app: &App, target: HitTarget| -> Option<(u16, u16)> {
        let hits = app.hit_map().borrow();
        for row in 0..34 {
            for col in 0..120 {
                if hits.hit_test(col, row) == Some(target) {
                    return Some((col, row));
                }
            }
        }
        None
    };

    let (tab_col, tab_row) = find_target(&app, HitTarget::PluginViewTab(1)).expect("tab 1 hit");
    let (filter_col, filter_row) =
        find_target(&app, HitTarget::PluginViewFilter(0)).expect("filter 0 hit");
    let (close_col, close_row) = find_target(
        &app,
        HitTarget::PluginViewAction(PluginViewFooterAction::Close),
    )
    .expect("close hit");

    let click = |col: u16, row: u16| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };

    assert_eq!(
        app.handle_mouse(click(filter_col, filter_row)),
        Some(AppAction::InvokePluginCommand {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "day".into(),
        })
    );

    assert_eq!(app.handle_mouse(click(tab_col, tab_row)), None);
    match app.fullscreen() {
        Some(FullscreenMode::PluginView(state)) => assert_eq!(state.active_tab, 1),
        other => panic!("expected PluginView, got {other:?}"),
    }

    assert_eq!(app.handle_mouse(click(close_col, close_row)), None);
    assert!(app.fullscreen().is_none());
}

#[test]
fn render_plugin_view_trims_oldest_heatmap_weeks_on_narrow_viewport() {
    let days: Vec<HeatmapDay> = (0..350u32)
        .map(|offset| {
            let month = 1 + (offset / 30).min(11);
            let dom = 1 + (offset % 28);
            HeatmapDay {
                date: format!("2026-{month:02}-{dom:02}"),
                value: u64::from(offset),
                level: u8::try_from(offset % 5).expect("level"),
            }
        })
        .collect();

    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        PluginView {
            title: "Activity".into(),
            filters: Vec::new(),
            active_filter: None,
            tabs: vec![ViewTab {
                id: "activity".into(),
                label: "Activity".into(),
                scope_label: None,
                filterable: false,
                blocks: vec![ViewBlock::Heatmap {
                    title: "Yearly Activity".into(),
                    subtitle: None,
                    days,
                    metric_label: "turns".into(),
                }],
            }],
        },
    );

    let screen = render_snapshot(&app, 72, 20);
    assert!(screen.contains("Dec"));
    assert!(!screen.contains("Jan"));
}

#[test]
fn render_plugin_view_vertical_scroll_updates_visible_body_rows() {
    let rows: Vec<Vec<String>> = (1..=30)
        .map(|i| vec![format!("row-{i:02}"), format!("{i}")])
        .collect();
    let mut app = App::new(TEST_MODEL);
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        PluginView {
            title: "Long Table".into(),
            filters: Vec::new(),
            active_filter: None,
            tabs: vec![ViewTab {
                id: "rows".into(),
                label: "Rows".into(),
                scope_label: None,
                filterable: false,
                blocks: vec![ViewBlock::Table {
                    title: None,
                    columns: vec![
                        TableColumn {
                            header: "Name".into(),
                            align: ColumnAlign::Left,
                            priority: 0,
                        },
                        TableColumn {
                            header: "Count".into(),
                            align: ColumnAlign::Right,
                            priority: 1,
                        },
                    ],
                    rows,
                    footer: None,
                }],
            }],
        },
    );

    let top = render_snapshot(&app, 80, 14);
    assert!(top.contains("row-01"));
    assert!(!top.contains("row-30"));

    app.handle_key(key(crossterm::event::KeyCode::End));
    let bottom = render_snapshot(&app, 80, 14);
    assert!(!bottom.contains("row-01"));
    assert!(bottom.contains("row-30"));

    app.handle_key(key(crossterm::event::KeyCode::Home));
    let back_to_top = render_snapshot(&app, 80, 14);
    assert!(back_to_top.contains("row-01"));
}
