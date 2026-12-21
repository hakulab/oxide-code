use std::sync::Arc;

use ox_core::plugin::{PluginClient, PluginLifecycleEvent, PluginManifest, ToolDefinition};
use ox_core::test_support::ScriptedPlugin;
use ox_protocol::plugin::{PluginServiceState, PluginServiceStatus};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::style::Style;
use serde_json::json;
use unicode_width::UnicodeWidthStr as _;

use super::lists::fit_palette_row;
use super::scrollable::{StatusRow, fit_status_row};
use super::{OverlayChrome, overlay_height, render_overlay};
use crate::app::{App, PluginLoadKind};
use crate::input::overlay::{Overlay, PaletteEntry, PaletteTarget, PermissionChoice};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::statusline::parse_ansi_lines;
use crate::render::ui::slice_horizontal_input_window;
use crate::style::theme::{RenderCtx, Theme};
use crate::test_support::{buffer_text, line_text};

#[test]
fn fit_palette_row_hides_shortcut_then_description_then_truncates_name() {
    let entry = PaletteEntry {
        name: "/clear".into(),
        description: "Clear transcript".into(),
        shortcut: Some("Ctrl+L".into()),
        target: PaletteTarget::SlashCommand("clear".into()),
    };
    let render = |width: usize| -> String {
        let line = fit_palette_row(
            &entry,
            ">  ",
            12,
            width,
            Style::default(),
            Style::default(),
            false,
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
    let app = App::new("test-model");
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };

    let streaming = Overlay::info("btw: quick", "", true);
    let h = overlay_height(&app, &streaming, ctx, 22, false);
    assert_eq!(h, 3);
    let text = draw_overlay_text(&app, &streaming, ctx, 60, h);
    assert!(text.contains("btw: quick"));
    assert!(text.contains("⠋ streaming..."));
    assert!(text.contains("⠋ Thinking..."));

    let body = (1..=15)
        .map(|n| format!("Line {n}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let loaded = Overlay::info("btw: quick", body, false);
    let h = overlay_height(&app, &loaded, ctx, 22, false);
    assert_eq!(h, 14);
    assert_eq!(overlay_height(&app, &loaded, ctx, 40, false), 31);
    assert_eq!(overlay_height(&app, &loaded, ctx, 12, false), 6);

    let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
    assert!(text.contains("↑/↓ scroll · c copy · Esc close"));
    assert!(text.contains("↓ 1-12/29"));

    loaded.scroll(4, false);
    let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
    assert!(text.contains("c copy"));
    assert!(text.contains("↑↓ 5-16/29"));
    assert!(!text.contains("Line 1\n"));
    assert!(text.contains("Line 3"));

    loaded.scroll(500, false);
    let text = draw_overlay_text(&app, &loaded, ctx, 60, h);
    assert!(text.contains("↑ 18-29/29"));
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
    let app = App::new("test-model");
    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 60,
        theme: &theme,
        expanded: false,
    };
    let short = Overlay::info("btw: quick", "Short answer", false);
    let h = overlay_height(&app, &short, ctx, 24, false);
    assert_eq!(h, 3);
    let text = draw_overlay_text(&app, &short, ctx, 60, h);
    assert!(text.contains("c copy · Esc close"));
    assert!(!text.contains("scroll"));
    assert!(!text.contains("1-1/1"));
}

#[test]
fn confirm_overlay_renders_custom_labels_and_wraps_buttons_when_narrow() {
    let app = App::new("test-model");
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
        ascii: false,
    };

    let permission = Overlay::permission("Permission Required", "Allow `bash`?", false, None);
    let wide_h = overlay_height(&app, &permission, wide_ctx, 20, false);
    let narrow_h = overlay_height(&app, &permission, narrow_ctx, 20, false);
    assert_eq!(wide_h, 5);
    assert!(
        narrow_h > wide_h,
        "narrow width should wrap permission buttons onto an extra row"
    );

    let mut terminal = Terminal::new(TestBackend::new(24, narrow_h)).expect("test terminal");
    let mut hits = HitMap::default();
    terminal
        .draw(|frame| {
            render_overlay(
                &app,
                &permission,
                narrow_ctx,
                chrome,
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

    let mut app = App::new("test-model").with_plugins(vec![tools_plugin, bridge_plugin]);
    app.set_statusline_lines(parse_ansi_lines(["model | 12%"]));
    app.begin_plugin_load(PluginLoadKind::Reload);
    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
        plugin: "broken".into(),
        reason: "spawn failed\ncheck binary permissions".into(),
    });
    app.open_plugin_status_overlay();

    let theme = Theme::default();
    let ctx = RenderCtx {
        width: 84,
        theme: &theme,
        expanded: false,
    };
    let overlay = app.overlay().expect("inspector overlay").clone();
    let h = overlay_height(&app, &overlay, ctx, 24, false);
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
    assert!(text.contains("Esc close"));

    let mut expanded_overlay = overlay;
    if let Overlay::Inspector(ref mut state) = expanded_overlay {
        assert!(state.select_index(5));
        assert!(state.toggle_expand_selected());
    }
    let expanded_h = overlay_height(&app, &expanded_overlay, ctx, 24, false);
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
fn slice_horizontal_input_window_handles_wide_chars_at_narrow_width() {
    let (visible, cursor_col) = slice_horizontal_input_window("中", "中".len(), 2);
    assert_eq!(visible, "");
    assert_eq!(cursor_col, 0);

    let (visible, cursor_col) = slice_horizontal_input_window("中a", "中a".len(), 2);
    assert_eq!(visible, "a");
    assert_eq!(cursor_col, 1);

    let (visible, cursor_col) = slice_horizontal_input_window("中文", "中文".len(), 4);
    assert_eq!(visible, "文");
    assert_eq!(cursor_col, 2);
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

fn draw_overlay_text(
    app: &App,
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    width: u16,
    height: u16,
) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    let mut hits = HitMap::default();
    let chrome = OverlayChrome {
        search_icon: "?",
        spinner: "⠋",
        ascii: false,
    };
    terminal
        .draw(|frame| {
            render_overlay(
                app,
                overlay,
                ctx,
                chrome,
                frame,
                Rect::new(0, 0, width, height),
                &mut hits,
            );
        })
        .expect("draw overlay");
    buffer_text(terminal.backend().buffer())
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
