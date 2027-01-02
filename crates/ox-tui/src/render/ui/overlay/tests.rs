use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use ox_core::plugin::{PluginClient, PluginLifecycleEvent, PluginManifest, ToolDefinition};
use ox_core::test_support::{ScriptedPlugin, TEST_MODEL};
use ox_protocol::plugin::{PluginServiceState, PluginServiceStatus};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::json;
use unicode_width::UnicodeWidthStr as _;

use super::lists::{TwoColumnLayout, TwoColumnRow, TwoColumnStyle, fit_two_column_row};
use super::scrollable::{StatusRow, fit_status_row};
use super::{OverlayChrome, list_position_indicator, prepare_overlay};
use crate::app::{App, PluginLoadKind};
use crate::input::inspector::{InspectorItem, InspectorState, InspectorStatus};
use crate::input::overlay::{
    HelpAction, HelpEntry, HelpSource, Overlay, PermissionChoice, SelectItem,
};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::statusline::parse_ansi_lines;
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::{buffer_text, is_blank_boxed_row, line_text};

#[test]
fn fit_palette_row_hides_shortcut_then_description_then_truncates_name() {
    let entry = SelectItem::new("/clear")
        .with_description("Clear transcript")
        .with_shortcut("Ctrl+L");
    let render = |width: usize| -> String {
        let line = fit_two_column_row(
            TwoColumnRow {
                name: &entry.label,
                description: entry.description.as_deref().unwrap_or(""),
                tag: entry.shortcut.as_deref(),
            },
            ">  ",
            TwoColumnLayout {
                name_col_width: 12,
                inner_width: width,
                ascii: false,
            },
            TwoColumnStyle {
                name: Style::default(),
                detail: Style::default(),
            },
        );
        let text = line_text(&line);
        assert!(
            text.width() <= width,
            "width={width} exceeded by {text:?} (w={})",
            text.width()
        );
        text
    };

    assert_eq!(render(43), ">  /clear        Clear transcript  [Ctrl+L]");
    assert_eq!(render(42), ">  /clear        Clear transcript");
    assert_eq!(render(25), ">  /clear        Clear t…");
    assert_eq!(render(17), ">  /clear");
    assert_eq!(render(9), ">  /clear");
    assert_eq!(render(7), ">  /cl…");
    assert_eq!(render(3), ">  ");
    assert_eq!(render(2), ">…");
    assert_eq!(render(0), "");
}

#[test]
fn info_overlay_renders_streaming_placeholder_and_scrolled_markdown() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };

    let streaming = Overlay::info("btw: quick", "", true);
    let h = overlay_height(&app, &streaming, ctx, 14, false);
    assert_eq!(h, 5);
    let text = draw_overlay_text(&app, &streaming, ctx, 60, h);
    assert!(text.contains("btw: quick"));
    assert!(text.contains("⠋ streaming..."));
    assert!(text.contains("⠋ Thinking..."));

    let body = (1..=15)
        .map(|n| format!("Line {n}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let loaded = Overlay::info("btw: quick", body, false);
    let h = overlay_height(&app, &loaded, ctx, 14, false);
    assert_eq!(h, 14);
    assert_eq!(overlay_height(&app, &loaded, ctx, 32, false), 32);
    assert_eq!(overlay_height(&app, &loaded, ctx, 4, false), 6);

    let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
    assert!(text.contains("↑/↓ scroll · c copy · Esc/q close"));
    assert!(text.contains("↓ 1-10/29"));

    loaded.scroll(4, false);
    let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
    assert!(text.contains("c copy"));
    assert!(text.contains("↑↓ 5-14/29"));
    assert!(
        !text
            .lines()
            .any(|row| row.trim_matches(['│', ' ']) == "Line 1"),
        "scrolled info overlay must not show Line 1:\n{text}"
    );
    assert!(text.contains("Line 3"));

    loaded.scroll(500, false);
    let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
    assert!(text.contains("↑ 20-29/29"));
    let clamped = match &loaded {
        Overlay::Info { scroll, .. } => scroll.offset(),
        _ => unreachable!(),
    };
    assert!(clamped < 500);
    loaded.scroll(1, true);
    assert!(matches!(&loaded, Overlay::Info { scroll, .. } if scroll.offset() == clamped - 1));
}

#[test]
fn info_overlay_omits_scroll_indicator_and_hint_when_content_fits() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };
    let short = Overlay::info("btw: quick", "Short answer", false);
    let h = overlay_height(&app, &short, ctx, 16, false);
    assert_eq!(h, 5);
    let text = draw_overlay_text(&app, &short, ctx, 60, h);
    assert!(text.contains("c copy · Esc/q close"));
    assert!(!text.contains("scroll"));
    assert!(!text.contains("1-1/1"));
}

#[test]
fn scrollable_overlay_balances_internal_padding() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };
    let info = Overlay::info(
        "Context",
        indoc! {"
            Alpha

            Beta"
        },
        false,
    );

    let h = overlay_height(&app, &info, ctx, 20, false);
    let text = draw_overlay_text(&app, &info, ctx, 60, h);

    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(h, 7);
    assert_eq!(rows.len(), usize::from(h));
    assert!(rows[0].starts_with('╭'));
    assert!(rows[rows.len() - 1].starts_with('╰'));
    let top_row = rows[1];
    assert!(
        is_blank_boxed_row(top_row),
        "expected blank top padding row, got {top_row:?}"
    );
    let bottom_row = rows[rows.len() - 2];
    assert!(
        is_blank_boxed_row(bottom_row),
        "expected blank bottom padding row, got {bottom_row:?}"
    );
    assert!(rows[2].contains("Alpha"));
    assert!(rows[4].contains("Beta"));

    let long_body = (1..=29)
        .map(|n| format!("Line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let scrolled = Overlay::info("Context", long_body, false);

    let scrolled_h = overlay_height(&app, &scrolled, ctx, 14, false);
    _ = draw_overlay_text(&app, &scrolled, ctx, 60, scrolled_h);
    scrolled.scroll(4, false);
    let scrolled_text = draw_overlay_text(&app, &scrolled, ctx, 60, scrolled_h);

    let scrolled_rows: Vec<&str> = scrolled_text.lines().collect();
    assert_eq!(scrolled_h, 14);
    assert!(is_blank_boxed_row(scrolled_rows[1]));
    assert!(is_blank_boxed_row(scrolled_rows[scrolled_rows.len() - 2]));
    assert!(scrolled_text.contains("↑↓ 5-14/29"));

    for degenerate_h in 0..=5 {
        _ = draw_overlay_text(&app, &info, ctx, 60, degenerate_h);
    }
}

#[test]
fn info_overlay_trims_leading_and_trailing_blank_lines_for_symmetrical_padding() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };
    let overlay = Overlay::info("Context", "\n\nFirst line\n\nLast line\n\n   \n", false);
    let h = overlay_height(&app, &overlay, ctx, 16, false);
    assert_eq!(
        h, 7,
        "3 body lines + 2 borders + 2 symmetrical padding rows"
    );

    let text = draw_overlay_text(&app, &overlay, ctx, 60, h);
    let rows: Vec<&str> = text.lines().collect();
    assert!(is_blank_boxed_row(rows[1]), "top inner padding:\n{text}");
    assert!(rows[2].contains("First line"), "first body row:\n{text}");
    assert!(rows[4].contains("Last line"), "last body row:\n{text}");
    assert!(
        is_blank_boxed_row(rows[rows.len() - 2]),
        "bottom inner padding:\n{text}"
    );
}

#[test]
fn scrollable_overlay_degrades_padding_on_tight_heights() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };
    let long_body = (1..=29)
        .map(|n| format!("Line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let four_lines = indoc! {"
        Row 1
        Row 2
        Row 3
        Row 4"
    };
    let cases = [
        ("1_line_padded", "Only row", 5u16, 5u16, true, None),
        ("1_line_no_pad", "Only row", 4, 3, false, None),
        ("4_lines_padded", four_lines, 8, 8, true, None),
        ("4_lines_no_pad", four_lines, 7, 6, false, None),
        (
            "29_lines_padded",
            long_body.as_str(),
            8,
            8,
            true,
            Some("↓ 1-4/29"),
        ),
        (
            "29_lines_no_pad_5",
            long_body.as_str(),
            7,
            7,
            false,
            Some("↓ 1-5/29"),
        ),
        (
            "29_lines_no_pad_4",
            long_body.as_str(),
            4,
            6,
            false,
            Some("↓ 1-4/29"),
        ),
    ];

    for (label, body, max_h, expected_h, expect_padded, expected_indicator) in cases {
        let overlay = Overlay::info("Context", body, false);
        let h = overlay_height(&app, &overlay, ctx, max_h, false);
        assert_eq!(h, expected_h, "{label}: overlay height mismatch");
        let rendered = draw_overlay_text(&app, &overlay, ctx, 60, h);
        let rows: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            is_blank_boxed_row(rows[1]),
            expect_padded,
            "{label}: top padding mismatch in:\n{rendered}"
        );
        assert_eq!(
            is_blank_boxed_row(rows[rows.len() - 2]),
            expect_padded,
            "{label}: bottom padding mismatch in:\n{rendered}"
        );
        if let Some(indicator) = expected_indicator {
            assert!(
                rendered.contains(indicator),
                "{label}: expected `{indicator}` in:\n{rendered}"
            );
        }
    }
}

#[test]
fn inspector_overlay_pads_and_aligns_row_hits_across_normal_and_tight_heights() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };
    let overlay = Overlay::inspector(InspectorState::new(
        "Inspector",
        "empty",
        sample_inspector_items(4),
        Vec::new(),
    ));

    let normal_h = overlay_height(&app, &overlay, ctx, 16, false);
    assert_eq!(normal_h, 8);
    let (normal_text, normal_hits) = draw_overlay(&app, &overlay, ctx, 60, normal_h);
    let normal_rows: Vec<&str> = normal_text.lines().collect();
    assert!(is_blank_boxed_row(normal_rows[1]));
    assert!(is_blank_boxed_row(normal_rows[normal_rows.len() - 2]));
    assert_eq!(
        normal_hits.hit_test(4, 1),
        Some(HitTarget::OverlaySurface),
        "top blank padding row must hit OverlaySurface"
    );
    assert_eq!(
        normal_hits.hit_test(4, normal_h - 2),
        Some(HitTarget::OverlaySurface),
        "bottom blank padding row must hit OverlaySurface"
    );
    for idx in 0..4usize {
        let row_y = u16::try_from(idx + 2).expect("row fits u16");
        assert!(
            normal_rows[usize::from(row_y)].contains(&format!("item-{idx}")),
            "expected item-{idx} on row {row_y} in:\n{normal_text}"
        );
        assert_eq!(
            normal_hits.hit_test(4, row_y),
            Some(HitTarget::OverlayListRow(idx)),
            "row hit mismatch for item-{idx} at normal height"
        );
    }

    let (tight_text, tight_hits) = draw_overlay(&app, &overlay, ctx, 60, 6);
    let tight_rows: Vec<&str> = tight_text.lines().collect();
    for idx in 0..4usize {
        let row_y = u16::try_from(idx + 1).expect("row fits u16");
        assert!(
            tight_rows[usize::from(row_y)].contains(&format!("item-{idx}")),
            "expected item-{idx} on row {row_y} at tight height in:\n{tight_text}"
        );
        assert_eq!(
            tight_hits.hit_test(4, row_y),
            Some(HitTarget::OverlayListRow(idx)),
            "row hit mismatch for item-{idx} at tight height"
        );
    }

    let mut overflowing_state =
        InspectorState::new("Inspector", "empty", sample_inspector_items(8), Vec::new());
    assert!(overflowing_state.select_index(4));
    let overflowing = Overlay::inspector(overflowing_state);
    let (overflow_text, overflow_hits) = draw_overlay(&app, &overflowing, ctx, 60, 8);
    let overflow_rows: Vec<&str> = overflow_text.lines().collect();
    assert!(matches!(
        &overflowing,
        Overlay::Inspector(state) if state.scroll.offset() == 1
    ));
    let top_row = overflow_rows[1];
    assert!(
        is_blank_boxed_row(top_row),
        "expected blank top padding row when overflowing, got {top_row:?}"
    );
    let bottom_row = overflow_rows[6];
    assert!(
        is_blank_boxed_row(bottom_row),
        "expected blank bottom padding row when overflowing, got {bottom_row:?}"
    );
    assert!(
        overflow_rows[5].contains("item-4"),
        "expected item-4 on row 5 in:\n{overflow_text}"
    );
    assert_eq!(
        overflow_hits.hit_test(4, 1),
        Some(HitTarget::OverlaySurface),
        "overflowing top padding row must hit OverlaySurface"
    );
    assert_eq!(
        overflow_hits.hit_test(4, 5),
        Some(HitTarget::OverlayListRow(4)),
        "selected row item-4 must hit OverlayListRow(4) on row 5"
    );
    assert_eq!(
        overflow_hits.hit_test(4, 6),
        Some(HitTarget::OverlaySurface),
        "overflowing bottom padding row must hit OverlaySurface"
    );
}

#[test]
fn confirm_overlay_renders_custom_labels_and_wraps_buttons_when_narrow() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let wide_ctx = RenderCtx {
        width: 40,
        theme: &theme,
        expanded: false,
    };
    let narrow_ctx = RenderCtx {
        width: 24,
        theme: &theme,
        expanded: false,
    };
    let chrome = OverlayChrome {
        search_icon: "?",
        spinner: "⠋",
        dismiss: crate::input::dismiss::DismissPolicy::EscOnly,
        ascii: false,
    };

    let permission = Overlay::permission("Permission Required", "Allow `bash`?", false, None);
    let wide_h = overlay_height(&app, &permission, wide_ctx, 12, false);
    let narrow_h = overlay_height(&app, &permission, narrow_ctx, 12, false);
    assert_eq!(wide_h, 5);
    assert!(
        narrow_h > wide_h,
        "narrow width should wrap permission buttons onto an extra row"
    );

    let mut terminal = Terminal::new(TestBackend::new(24, narrow_h)).expect("test terminal");
    let mut hits = HitMap::default();
    terminal
        .draw(|frame| {
            prepare_overlay(&app, &permission, narrow_ctx, chrome, narrow_h).render(
                frame,
                Rect::new(0, 0, 24, narrow_h),
                &mut hits,
            );
        })
        .expect("draw wrapped permission overlay");
    let text = buffer_text(terminal.backend().buffer());
    assert!(text.contains("[y] Allow once"));
    assert!(text.contains("[n] Deny"));

    let allow_row = text
        .lines()
        .position(|line| line.contains("[y] Allow once"))
        .expect("allow button row");
    let deny_row = text
        .lines()
        .position(|line| line.contains("[n] Deny"))
        .expect("deny button row");
    assert_ne!(
        allow_row, deny_row,
        "buttons should render on separate rows"
    );
    assert_eq!(
        hits.hit_test(3, u16::try_from(allow_row).expect("row fits in u16")),
        Some(HitTarget::PermissionButton(PermissionChoice::AllowOnce))
    );
    assert_eq!(
        hits.hit_test(3, u16::try_from(deny_row).expect("row fits in u16")),
        Some(HitTarget::PermissionButton(PermissionChoice::DenyOnce))
    );
}

#[tokio::test]
async fn plugin_status_overlay_renders_loading_plugins_services_statusline_and_scrolls() {
    let tools_plugin = connect_test_plugin(
        "tools",
        "1.2.0",
        vec![ToolDefinition {
            name: "read".into(),
            description: "Read file".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }],
        Vec::new(),
    )
    .await;
    let bridge_plugin = connect_test_plugin(
        "bridge",
        "0.4.0",
        Vec::new(),
        vec![
            PluginServiceStatus {
                name: "docs".into(),
                state: PluginServiceState::Ready,
                summary: Some("3 tools".into()),
                error: None,
            },
            PluginServiceStatus {
                name: "search".into(),
                state: PluginServiceState::Degraded,
                summary: Some("slow index".into()),
                error: None,
            },
            PluginServiceStatus {
                name: "remote".into(),
                state: PluginServiceState::Failed,
                summary: None,
                error: Some("connection refused".into()),
            },
        ],
    )
    .await;

    let mut app = App::new(TEST_MODEL).with_plugins(vec![tools_plugin, bridge_plugin]);
    app.set_statusline_lines(parse_ansi_lines(["model | 12%"]));
    app.begin_plugin_load(PluginLoadKind::Reload);
    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
        plugin: "broken".into(),
        reason: indoc! {"
            spawn failed
            check binary permissions"
        }
        .into(),
    });
    app.open_plugin_status_overlay();

    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 84,
        theme: &theme,
        expanded: false,
    };
    let overlay = app.overlay().expect("inspector overlay").clone();
    let h = overlay_height(&app, &overlay, ctx, 16, false);
    assert!(h >= 8, "expected height >= 8, got {h}");

    let text = draw_overlay_text(&app, &overlay, ctx, 84, h);
    assert!(text.contains("Plugins"));
    assert!(text.contains("⠋ Reloading plugins..."));
    assert!(text.contains("tools v1.2.0  1 tool"));
    assert!(text.contains("bridge v0.4.0  ready"));
    assert!(text.contains("docs  3 tools"));
    assert!(text.contains("search  slow index"));
    assert!(text.contains("remote  connection refused"));
    assert!(text.contains("broken  unavailable: spawn failed"));
    assert!(text.contains("statusline  active"));
    assert!(text.contains("r restart"));
    assert!(text.contains("R reload all"));
    assert!(text.contains("Esc/q close"));

    let mut expanded_overlay = overlay;
    if let Overlay::Inspector(ref mut state) = expanded_overlay {
        assert!(state.select_index(5));
        assert!(state.toggle_expand_selected());
    }
    let expanded_h = overlay_height(&app, &expanded_overlay, ctx, 16, false);
    let expanded_text = draw_overlay_text(&app, &expanded_overlay, ctx, 84, expanded_h);
    assert!(expanded_text.contains("check binary permissions"));
    assert!(expanded_text.contains("Enter collapse"));

    _ = draw_overlay_text(&app, &expanded_overlay, ctx, 84, 6);
    expanded_overlay.scroll(2, false);
    let scrolled = draw_overlay_text(&app, &expanded_overlay, ctx, 84, 6);
    assert!(scrolled.contains("↑↓ 3-6/"));
    assert!(!scrolled.contains("Reloading plugins..."));
}

#[test]
fn fit_status_row_styles_detail_separator_with_detail_style() {
    let selected = Theme::default().overlay.selected;
    let row = StatusRow {
        indent: "> ",
        icon: "!",
        icon_style: Style::default(),
        name: "plugins",
        name_style: selected,
        version: None,
        detail: "1 plugin degraded",
        detail_style: selected,
    };

    let line = fit_status_row(&row, 60, false);
    let detail_span = line
        .spans
        .iter()
        .find(|span| span.content.as_ref() == "  1 plugin degraded")
        .expect("separator and detail should be rendered in one styled span");
    assert_eq!(detail_span.style.fg, selected.fg);
    assert_eq!(detail_span.style.bg, selected.bg);
    assert_eq!(detail_span.style.add_modifier, selected.add_modifier);
    assert!(
        !line
            .spans
            .iter()
            .any(|span| span.content.as_ref() == "  " && span.style != selected),
        "separator between name and detail must not be an unstyled gap: {:?}",
        line.spans
    );
}

#[test]
fn non_filterable_select_overlay_omits_search_bar_and_uses_esc_or_q_hint() {
    let mut app = App::new(TEST_MODEL);
    app.open_mode_picker();
    let overlay = app.overlay().expect("mode picker overlay");
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 72,
        theme: &theme,
        expanded: false,
    };

    let h = overlay_height(&app, overlay, ctx, 20, false);
    let text = draw_overlay_text(&app, overlay, ctx, 72, h);
    assert!(
        text.contains("↑/↓ select · Enter confirm · Esc/q cancel"),
        "non-filterable select must advertise Esc/q cancel:\n{text}"
    );
    assert!(
        text.contains("1/3"),
        "non-filterable select must show position counter:\n{text}"
    );
    assert!(
        !text.contains("Type to filter..."),
        "non-filterable select must omit search bar:\n{text}"
    );
    assert!(
        !text.contains('⌕'),
        "non-filterable select must omit search icon:\n{text}"
    );
}

#[test]
fn list_position_indicator_handles_empty_fit_and_overflow_bounds() {
    assert_eq!(list_position_indicator(0, 0..0, 0, false), None);
    assert_eq!(
        list_position_indicator(1, 0..3, 3, false).as_deref(),
        Some(" 2/3 ")
    );
    assert_eq!(
        list_position_indicator(0, 0..6, 10, false).as_deref(),
        Some(" ↓ 1/10 ")
    );
    assert_eq!(
        list_position_indicator(4, 2..8, 10, false).as_deref(),
        Some(" ↑↓ 5/10 ")
    );
    assert_eq!(
        list_position_indicator(9, 4..10, 10, false).as_deref(),
        Some(" ↑ 10/10 ")
    );
    assert_eq!(
        list_position_indicator(0, 0..6, 10, true).as_deref(),
        Some(" v 1/10 ")
    );
    assert_eq!(
        list_position_indicator(4, 2..8, 10, true).as_deref(),
        Some(" ^v 5/10 ")
    );
    assert_eq!(
        list_position_indicator(9, 4..10, 10, true).as_deref(),
        Some(" ^ 10/10 ")
    );
}

#[test]
fn single_item_select_omits_vertical_nav_hint() {
    let app = App::new(TEST_MODEL);
    let overlay = Overlay::select("Single", vec!["only-choice".into()]);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };

    let h = overlay_height(&app, &overlay, ctx, 16, false);
    let text = draw_overlay_text(&app, &overlay, ctx, 60, h);
    assert!(
        text.contains("Enter confirm · Esc cancel"),
        "single-item select should keep confirm and cancel hints:\n{text}"
    );
    assert!(
        !text.contains("↑/↓ select"),
        "single-item select should omit vertical nav hint:\n{text}"
    );
    assert!(
        text.contains("1/1"),
        "single-item select should show 1/1:\n{text}"
    );
}

#[test]
fn help_overlay_renders_wrapped_details_footer_and_short_viewport_bounds() {
    let app = App::new(TEST_MODEL);
    let entries = vec![
        HelpEntry {
            name: "/model".into(),
            source: HelpSource::BuiltIn,
            description:
                "Switch the active model or open the searchable model picker for this session."
                    .into(),
            usage: Some("[name]".into()),
            aliases: vec!["/m".into()],
            shortcut: None,
            meta: Vec::new(),
            action: Some(HelpAction::Prefill("/model ".into())),
        },
        HelpEntry {
            name: "/palette".into(),
            source: HelpSource::BuiltIn,
            description: "Open searchable command palette".into(),
            usage: None,
            aliases: Vec::new(),
            shortcut: None,
            meta: Vec::new(),
            action: Some(HelpAction::RunCommand("palette".into())),
        },
        HelpEntry {
            name: "quit".into(),
            source: HelpSource::Keybinding,
            description: "Exit the TUI".into(),
            usage: None,
            aliases: Vec::new(),
            shortcut: Some("(unbound)".into()),
            meta: Vec::new(),
            action: None,
        },
    ];
    let mut overlay = Overlay::help("Help", entries, None, '/');
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 64,
        theme: &theme,
        expanded: false,
    };

    let h = overlay_height(&app, &overlay, ctx, 20, false);
    let text = draw_overlay_text(&app, &overlay, ctx, 64, h);
    assert!(text.contains("Help"), "missing title:\n{text}");
    assert!(
        text.contains("Usage: /model [name]"),
        "missing usage detail:\n{text}"
    );
    assert!(
        text.contains("Aliases: /m"),
        "missing alias detail:\n{text}"
    );
    assert!(
        text.contains("↑/↓ select · Enter prefill · Esc close"),
        "missing prefill footer hint:\n{text}"
    );
    assert!(text.contains("1/3"), "missing position counter:\n{text}");

    overlay.move_selection(1);
    let run_text = draw_overlay_text(&app, &overlay, ctx, 64, h);
    assert!(
        run_text.contains("↑/↓ select · Enter run · Esc close"),
        "missing run footer hint:\n{run_text}"
    );
    assert!(
        run_text.contains("2/3"),
        "missing updated position:\n{run_text}"
    );

    overlay.move_selection(1);
    let noop_text = draw_overlay_text(&app, &overlay, ctx, 64, h);
    assert!(
        noop_text.contains("↑/↓ select · Esc close"),
        "non-actionable entry should omit Enter hint:\n{noop_text}"
    );
    assert!(
        !noop_text.contains("Enter "),
        "non-actionable entry must not show Enter hint:\n{noop_text}"
    );
    assert!(
        noop_text.contains("3/3"),
        "missing final position:\n{noop_text}"
    );

    // Short viewport drops vertical padding and caps detail rows cleanly.
    overlay.move_selection(-2);
    let short_h = overlay_height(&app, &overlay, ctx, 6, false);
    assert_eq!(short_h, 6);
    let short_text = draw_overlay_text(&app, &overlay, ctx, 64, short_h);
    assert!(
        short_text.contains("/model"),
        "missing item row:\n{short_text}"
    );
    assert!(
        !short_text.contains("Usage:"),
        "short viewport must omit detail rows:\n{short_text}"
    );
}

#[test]
fn select_overlay_hints_adapt_for_empty_structured_custom_and_placeholder_states() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };

    let empty_select = Overlay::select("Pick", Vec::new());
    let select_h = overlay_height(&app, &empty_select, ctx, 12, false);
    let select_text = draw_overlay_text(&app, &empty_select, ctx, 60, select_h);
    assert!(
        !select_text.contains("Enter confirm"),
        "empty Select overlay must omit Enter confirm:\n{select_text}"
    );

    let empty_palette = Overlay::select_items("Command Palette", Vec::new());
    let palette_h = overlay_height(&app, &empty_palette, ctx, 12, false);
    let palette_text = draw_overlay_text(&app, &empty_palette, ctx, 60, palette_h);
    assert!(
        !palette_text.contains("Enter "),
        "empty structured Select overlay must omit Enter hint:\n{palette_text}"
    );

    let structured_select = Overlay::select_items(
        "Command Palette",
        vec![SelectItem::new("/btw").with_description("Ask side question")],
    );
    let structured_h = overlay_height(&app, &structured_select, ctx, 12, false);
    let structured_text = draw_overlay_text(&app, &structured_select, ctx, 60, structured_h);
    assert!(
        structured_text.contains("Enter confirm"),
        "non-empty structured Select entry must show Enter confirm:\n{structured_text}"
    );

    let mut custom_select = Overlay::select_with_options(
        "Custom Picker",
        vec![SelectItem::new("Alpha").with_group("Choices")],
        Some("Filter or type custom...".into()),
        true,
    );
    let custom_empty_h = overlay_height(&app, &custom_select, ctx, 12, false);
    let custom_empty_text = draw_overlay_text(&app, &custom_select, ctx, 60, custom_empty_h);
    assert!(
        custom_empty_text.contains("Filter or type custom..."),
        "custom placeholder should render:\n{custom_empty_text}"
    );
    assert!(
        custom_empty_text.contains("[Choices]"),
        "group-only structured item should render group tag:\n{custom_empty_text}"
    );
    for ch in "zzz".chars() {
        _ = custom_select.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let custom_typed_h = overlay_height(&app, &custom_select, ctx, 12, false);
    let custom_typed_text = draw_overlay_text(&app, &custom_select, ctx, 60, custom_typed_h);
    assert!(
        custom_typed_text.contains("Enter submit"),
        "allow_custom with unmatched query must show Enter submit:\n{custom_typed_text}"
    );

    let mut no_custom =
        Overlay::select_with_options("Strict Picker", vec![SelectItem::new("Alpha")], None, false);
    for ch in "zzz".chars() {
        _ = no_custom.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(
        no_custom.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        None
    );
    let strict_h = overlay_height(&app, &no_custom, ctx, 12, false);
    let strict_text = draw_overlay_text(&app, &no_custom, ctx, 60, strict_h);
    assert!(
        !strict_text.contains("Enter submit"),
        "allow_custom: false must omit Enter submit:\n{strict_text}"
    );

    let generic_select = Overlay::select("Pick item", vec!["one".into()]);
    let generic_h = overlay_height(&app, &generic_select, ctx, 12, false);
    let generic_text = draw_overlay_text(&app, &generic_select, ctx, 60, generic_h);
    assert!(
        !generic_text.contains("Tab scope"),
        "generic Select overlay must omit Tab scope:\n{generic_text}"
    );

    let mut reverse_app = App::new(TEST_MODEL);
    reverse_app.set_input("cargo test".into());
    _ = reverse_app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    _ = reverse_app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    let reverse_overlay = reverse_app.overlay().expect("reverse search overlay");
    let reverse_h = overlay_height(&reverse_app, reverse_overlay, ctx, 12, false);
    let reverse_text = draw_overlay_text(&reverse_app, reverse_overlay, ctx, 60, reverse_h);
    assert!(
        reverse_text.contains("Tab scope")
            && reverse_text.contains("Reverse search (this project)"),
        "ReverseSearch overlay must show Tab scope and project scope title:\n{reverse_text}"
    );
}

#[test]
fn short_viewport_searchable_list_keeps_selected_item_visible_and_omits_rows_when_no_room() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 50,
        theme: &theme,
        expanded: false,
    };
    let items: Vec<String> = (0..10).map(|i| format!("choice-{i:02}")).collect();
    let overlay = Overlay::select_with_selected("Pick", items, 8);

    // Height 6: 2 border rows + 2 search header rows + 2 item rows.
    let (short_text, short_hits) = draw_overlay(&app, &overlay, ctx, 50, 6);
    assert!(
        short_text.contains("choice-08"),
        "selected item must stay visible on a short viewport:\n{short_text}"
    );
    let selected_row = short_text
        .lines()
        .position(|line| line.contains("choice-08"))
        .expect("selected item row");
    assert_eq!(
        short_hits.hit_test(4, u16::try_from(selected_row).expect("row fits in u16")),
        Some(HitTarget::OverlayListRow(8))
    );

    // Height 4: 2 border rows + 2 search header rows -> 0 item rows available.
    let (tiny_text, tiny_hits) = draw_overlay(&app, &overlay, ctx, 50, 4);
    assert!(
        !tiny_text.contains("choice-"),
        "tiny viewport with no item rows must omit list items:\n{tiny_text}"
    );
    for y in 0..4u16 {
        assert!(
            !matches!(tiny_hits.hit_test(4, y), Some(HitTarget::OverlayListRow(_))),
            "tiny viewport must not register item hit targets on row {y}"
        );
    }
}

#[test]
fn short_viewport_confirm_and_permission_prompts_keep_buttons_and_hit_targets_visible() {
    let app = App::new(TEST_MODEL);
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };

    // Confirm overlay with height 3 -> inner height 1, matching its single button row.
    let confirm = Overlay::confirm("Confirm", "Proceed with action?");
    let (confirm_text, confirm_hits) = draw_overlay(&app, &confirm, ctx, 60, 3);
    assert!(
        confirm_text.contains("[Yes]") && confirm_text.contains("[No]"),
        "confirm buttons must stay visible at inner height 1:\n{confirm_text}"
    );
    let confirm_row = confirm_text
        .lines()
        .position(|line| line.contains("[Yes]"))
        .expect("confirm button row");
    assert_eq!(
        confirm_hits.hit_test(3, u16::try_from(confirm_row).expect("row fits in u16")),
        Some(HitTarget::ConfirmButton(true))
    );

    // At height 4 (inner height 2), body text wins over the decorative spacer so the first inner
    // row renders the body without a leading blank line.
    let (confirm_body_text, _) = draw_overlay(&app, &confirm, ctx, 60, 4);
    let confirm_body_lines: Vec<&str> = confirm_body_text.lines().collect();
    assert!(
        confirm_body_lines[1].contains("Proceed with action?")
            && confirm_body_lines[2].contains("[Yes]"),
        "confirm at height 4 must show body on first inner row without leading blank:\n{confirm_body_text}"
    );

    // Permission overlay with `allow_session = true` wraps its 4 buttons onto 2 rows at width 60.
    // At height 4 (inner height 2 == button_rows.len()), spacers and session rule drop so both
    // button rows remain visible and clickable.
    let permission = Overlay::permission(
        "Permission Required",
        "Allow `bash`?",
        true,
        Some("bash: cargo test".into()),
    );
    let (perm_tiny_text, perm_tiny_hits) = draw_overlay(&app, &permission, ctx, 60, 4);
    assert!(
        perm_tiny_text.contains("[y] Allow once") && perm_tiny_text.contains("[n] Deny"),
        "permission buttons must stay visible at inner height == button_rows:\n{perm_tiny_text}"
    );
    assert!(
        !perm_tiny_text.contains("cargo test"),
        "session rule must drop when inner height equals button rows:\n{perm_tiny_text}"
    );
    let allow_row = perm_tiny_text
        .lines()
        .position(|line| line.contains("[y] Allow once"))
        .expect("allow button row");
    let deny_row = perm_tiny_text
        .lines()
        .position(|line| line.contains("[n] Deny"))
        .expect("deny button row");
    assert_eq!(
        perm_tiny_hits.hit_test(3, u16::try_from(allow_row).expect("row fits in u16")),
        Some(HitTarget::PermissionButton(PermissionChoice::AllowOnce))
    );
    assert_eq!(
        perm_tiny_hits.hit_test(3, u16::try_from(deny_row).expect("row fits in u16")),
        Some(HitTarget::PermissionButton(PermissionChoice::DenyOnce))
    );

    // At height 5 (inner height 3), spacers drop so the session rule and both button rows fit.
    let (perm_compact_text, _) = draw_overlay(&app, &permission, ctx, 60, 5);
    assert!(
        perm_compact_text.contains("cargo test")
            && perm_compact_text.contains("[y] Allow once")
            && perm_compact_text.contains("[n] Deny"),
        "compact permission prompt must keep session rule and buttons when all fit:\n{perm_compact_text}"
    );

    // At heights 6 and 7, body text wins over decorative spacers so the first inner row shows the
    // body without a leading blank line.
    for height in [6, 7] {
        let (perm_body_text, _) = draw_overlay(&app, &permission, ctx, 60, height);
        let lines: Vec<&str> = perm_body_text.lines().collect();
        assert!(
            lines[1].contains("Allow bash?")
                && perm_body_text.contains("cargo test")
                && perm_body_text.contains("[y] Allow once")
                && perm_body_text.contains("[n] Deny"),
            "permission at height {height} must show body on first inner row without leading blank:\n{perm_body_text}"
        );
    }
}

fn overlay_height(
    app: &App,
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    max_height: u16,
    ascii: bool,
) -> u16 {
    let chrome = OverlayChrome {
        search_icon: "?",
        spinner: "⠋",
        dismiss: overlay.dismiss_policy(),
        ascii,
    };
    prepare_overlay(app, overlay, ctx, chrome, max_height).height()
}

fn draw_overlay_text(
    app: &App,
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    width: u16,
    height: u16,
) -> String {
    draw_overlay(app, overlay, ctx, width, height).0
}

fn draw_overlay(
    app: &App,
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    width: u16,
    height: u16,
) -> (String, HitMap) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    let mut hits = HitMap::default();
    let chrome = OverlayChrome {
        search_icon: "?",
        spinner: "⠋",
        dismiss: overlay.dismiss_policy(),
        ascii: false,
    };
    let render_ctx = RenderCtx { width, ..ctx };
    terminal
        .draw(|frame| {
            prepare_overlay(app, overlay, render_ctx, chrome, height).render(
                frame,
                Rect::new(0, 0, width, height),
                &mut hits,
            );
        })
        .expect("draw overlay");
    (buffer_text(terminal.backend().buffer()), hits)
}

fn sample_inspector_items(count: usize) -> Vec<InspectorItem> {
    (0..count)
        .map(|idx| InspectorItem {
            id: format!("item-{idx}"),
            depth: 0,
            status: InspectorStatus::Ok,
            name: format!("item-{idx}"),
            tag: None,
            summary: format!("summary {idx}"),
            details: Vec::new(),
            actions: Vec::new(),
        })
        .collect()
}

async fn connect_test_plugin(
    name: &str,
    version: &str,
    tools: Vec<ToolDefinition>,
    services: Vec<PluginServiceStatus>,
) -> Arc<PluginClient> {
    let manifest = PluginManifest {
        tools,
        services,
        ..PluginManifest::new(name, version)
    };
    Arc::new(
        ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect scripted plugin"),
    )
}
