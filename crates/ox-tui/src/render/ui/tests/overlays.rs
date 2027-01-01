use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use futures_util::StreamExt as _;
use indoc::{formatdoc, indoc};
use insta::assert_snapshot;
use ox_core::agent::{Agent, AgentConfig, AgentEvent, AgentStopReason, RunOptions};
use ox_core::client::StopReason;
use ox_core::context::format_context_breakdown_markdown;
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use ox_core::message::Message;
use ox_core::plugin::SessionContextSnapshot;
use ox_core::subagent::TeammateState;
use ox_core::test_support::{
    ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, TEST_PROVIDER, text_turn, tool_call_turn,
};
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, ToolContext, ToolRegistry};
use ratatui::layout::Position;
use serde_json::{Value, json};
use tempfile::TempDir;
use unicode_width::UnicodeWidthStr as _;

use super::{
    assert_cell_style, key, render_buffer, render_frame, render_snapshot, render_snapshot_matrix,
    render_to_string, rounded_box_bounds, row_text, test_app, type_text,
};
use crate::app::{App, PERMISSION_GUARD_WINDOW};
use crate::input::inspector::{InspectorItem, InspectorState, InspectorStatus};
use crate::input::overlay::{Overlay, PaletteEntry, PaletteTarget, PermissionChoice};
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::permissions::{PendingPermissionRequest, permission_channel};
use crate::render::hit_map::HitTarget;
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::statusline::{StatusLineConfig, parse_ansi_lines};
use crate::style::config::{LayoutSlot, TuiConfig, load_builtin_tui_preset, resolve_tui_config};
use crate::style::theme::Theme;
use crate::test_support::{
    buffer_text, enqueue_permission, find_text, is_blank_boxed_row, line_text, spawn_subagent_event,
};

#[test]
fn render_displays_inline_overlays_between_transcript_and_input() {
    let mut app = test_app();
    app.open_overlay(Overlay::select(
        "Model",
        vec![TEST_MODEL.into(), TEST_MODEL_ALT.into()],
    ));
    let select = render_snapshot(&app, 90, 16);

    type_text(&mut app, "alt");
    let select_filtered = render_snapshot(&app, 90, 16);

    app.open_overlay(Overlay::confirm("Clear", "Discard history?"));
    let confirm = render_snapshot(&app, 90, 16);

    app.open_overlay(Overlay::input("Tag"));
    let input = render_snapshot(&app, 90, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("select", select),
        ("select_filtered", select_filtered),
        ("confirm", confirm),
        ("input", input),
    ]));
}

#[test]
fn render_select_overlay_slides_window_past_visible_limit() {
    let mut app = test_app();
    let items: Vec<String> = (0..10).map(|i| format!("option-{i}")).collect();
    app.open_overlay(Overlay::select("Pick", items));

    for _ in 0..7 {
        app.handle_key(key(KeyCode::Down));
    }

    assert_snapshot!(render_snapshot(&app, 90, 20));
}

#[test]
fn render_confirm_overlay_renders_markdown_inline_code_and_wraps() {
    let mut app = test_app();
    app.open_overlay(Overlay::confirm(
        "Approve tool execution",
        "Allow `bash` to run `cargo test -p ox-tui --test tui_previews`?",
    ));

    let buf = render_buffer(&app, 90, 16);

    let msg_y = (0..buf.area.height)
        .find(|&y| row_text(&buf, y).contains("Allow bash to run"))
        .expect("rendered confirm message row");
    let msg_line = row_text(&buf, msg_y);
    assert!(
        !msg_line.contains('`'),
        "confirm message should not show raw backticks:\n{msg_line}"
    );
    assert!(msg_line.contains("cargo test -p ox-tui --test tui_previews"));

    let title_style = app.theme().overlay.title;
    let code_style = app.theme().markdown.inline_code;
    let allow_byte = msg_line.find("Allow").expect("Allow text");
    let bash_byte = msg_line.find("bash").expect("bash inline code");
    let allow_x = u16::try_from(msg_line[..allow_byte].width()).expect("fits u16");
    let bash_x = u16::try_from(msg_line[..bash_byte].width()).expect("fits u16");
    assert_eq!(buf[(allow_x, msg_y)].style().fg, title_style.fg);
    assert_eq!(buf[(bash_x, msg_y)].style().fg, code_style.fg);
    assert_eq!(buf[(bash_x, msg_y)].style().bg, code_style.bg);

    let narrow_screen = render_to_string(&app, 42, 16);
    let narrow_lines: Vec<&str> = narrow_screen.lines().collect();
    let first_msg_row = narrow_lines
        .iter()
        .position(|line| line.contains("Allow bash"))
        .expect("first wrapped confirm message row");
    assert!(
        narrow_lines[first_msg_row + 1..]
            .iter()
            .any(|line| line.contains("tui_previews?")),
        "expected wrapped tail on a subsequent row:\n{narrow_screen}"
    );
    assert!(narrow_screen.contains("[Yes]"));
    assert!(narrow_screen.contains("[No]"));
}

#[test]
fn render_palette_and_help_overlays() {
    let mut app = test_app();
    type_text(&mut app, "/help");
    app.handle_key(key(KeyCode::Enter));

    let help_rendered = render_to_string(&app, 90, 24);
    assert!(help_rendered.contains("Help"));
    assert!(help_rendered.contains("Type to filter..."));
    assert!(help_rendered.contains("Source:"));

    app.handle_key(key(KeyCode::Esc));
    app.open_palette();
    let default_screen = render_snapshot(&app, 90, 24);

    type_text(&mut app, "zzzz-no-match");
    let empty_filter = render_snapshot(&app, 90, 24);

    assert_snapshot!(render_snapshot_matrix([
        ("default", default_screen),
        ("empty_filter", empty_filter),
    ]));
}

#[test]
fn render_overlays_align_search_query_with_list_items_across_presets() {
    for (preset, expected_prefix) in [("default", "⌕  "), ("nerd", "\u{f002}  "), ("ascii", "? ")]
    {
        let preset_table = load_builtin_tui_preset(preset).expect("built-in preset");
        let cfg = resolve_tui_config(None, Some(&preset_table), &toml::Table::new())
            .expect("resolve built-in preset");

        let mut select_app = test_app().with_tui_config(cfg.clone());
        select_app.open_overlay(Overlay::select(
            "Model",
            vec!["alpha-model".into(), "beta-model".into()],
        ));
        let select_buf = render_buffer(&select_app, 90, 16);
        let query_row = (0..select_buf.area.height)
            .find_map(|y| {
                let row = row_text(&select_buf, y);
                row.contains("Type to filter...").then_some(row)
            })
            .expect("select search row");
        assert!(
            query_row.contains(&format!("{expected_prefix}Type to filter...")),
            "{preset}: expected {expected_prefix:?} before placeholder in `{query_row}`"
        );
        let item_row = (0..select_buf.area.height)
            .find_map(|y| {
                let row = row_text(&select_buf, y);
                row.contains("alpha-model").then_some(row)
            })
            .expect("select item row");
        let query_col = query_row[..query_row.find("Type to filter...").expect("query")].width();
        let item_col = item_row[..item_row.find("alpha-model").expect("item")].width();
        assert_eq!(
            query_col, item_col,
            "{preset}: select query col ({query_col}) should match item col ({item_col})\n{query_row}\n{item_row}"
        );

        let mut palette_app = test_app().with_tui_config(cfg);
        palette_app.open_palette();
        let palette_buf = render_buffer(&palette_app, 90, 24);
        let (palette_query_y, palette_query_row) = (0..palette_buf.area.height)
            .find_map(|y| {
                let row = row_text(&palette_buf, y);
                row.contains("Type to filter...").then_some((y, row))
            })
            .expect("palette search row");
        let palette_item_row = row_text(&palette_buf, palette_query_y + 2);
        let palette_query_col = palette_query_row
            [..palette_query_row.find("Type to filter...").expect("query")]
            .width();
        let marker = if palette_app.tui_config().glyphs.is_ascii() {
            '>'
        } else {
            '›'
        };
        let after_marker = palette_item_row
            .find(marker)
            .expect("palette selected marker")
            + marker.len_utf8();
        let item_start = after_marker
            + palette_item_row[after_marker..]
                .find(|ch: char| ch != ' ')
                .expect("palette item text");
        let palette_item_col = palette_item_row[..item_start].width();
        assert_eq!(
            palette_query_col, palette_item_col,
            "{preset}: palette query col ({palette_query_col}) should match item col ({palette_item_col})\n{palette_query_row}\n{palette_item_row}"
        );
    }
}

#[test]
fn render_overlay_and_completion_align_description_column() {
    struct AlignCase {
        name: &'static str,
        setup: fn(&mut App),
        selected_prefix: &'static str,
        unselected_prefix: &'static str,
    }

    let cases = [
        AlignCase {
            name: "palette",
            setup: App::open_palette,
            selected_prefix: "│ ›  ",
            unselected_prefix: "│    ",
        },
        AlignCase {
            name: "completion",
            setup: |app| {
                app.handle_key(key(KeyCode::Char('/')));
            },
            selected_prefix: "› /",
            unselected_prefix: "  /",
        },
    ];

    for case in cases {
        let mut app = test_app();
        (case.setup)(&mut app);

        let rendered = render_to_string(&app, 100, 24);
        let lines: Vec<&str> = rendered.lines().collect();
        let input_border_y = lines
            .iter()
            .rposition(|line| line.starts_with("────") || line.starts_with("----"))
            .expect("input border");
        let entry_lines: Vec<&str> = lines[..input_border_y]
            .iter()
            .copied()
            .filter(|line| {
                !is_blank_boxed_row(line)
                    && (line.contains(case.selected_prefix)
                        || line.contains(case.unselected_prefix))
            })
            .collect();
        assert!(
            entry_lines
                .iter()
                .any(|line| line.contains(case.selected_prefix)),
            "{}: expected a selected row with {:?}, got:\n{rendered}",
            case.name,
            case.selected_prefix
        );
        assert!(
            entry_lines
                .iter()
                .any(|line| line.contains(case.unselected_prefix)),
            "{}: expected an unselected row with {:?}, got:\n{rendered}",
            case.name,
            case.unselected_prefix
        );

        let desc_cols: Vec<usize> = entry_lines
            .iter()
            .map(|line| {
                let after_prefix = line
                    .split_once(case.selected_prefix)
                    .or_else(|| line.split_once(case.unselected_prefix))
                    .expect("row prefix")
                    .1;
                let gap = after_prefix.find("  ").expect("gap before description");
                let rest = &after_prefix[gap..];
                let desc_offset = rest
                    .find(|ch: char| ch != ' ')
                    .expect("non-space description start");
                gap + desc_offset
            })
            .collect();
        assert!(
            desc_cols.windows(2).all(|pair| pair[0] == pair[1]),
            "{}: descriptions should start at the same column, got {desc_cols:?} in:\n{rendered}",
            case.name
        );
    }
}

#[test]
fn render_completion_popup_and_shell_transcript_entry() {
    let mut app = test_app();
    app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
    app.record_shell_result("false".into(), "boom".into(), Some(1), false);

    type_text(&mut app, "/he");

    assert_snapshot!(render_snapshot(&app, 90, 24));
}

#[test]
fn render_completion_popup_formats_source_tags_and_nerd_icons() {
    struct SourceTagCase {
        name: &'static str,
        nerd: bool,
        prefix: char,
        candidates: Vec<TriggerCandidate>,
    }

    let mut past_window: Vec<TriggerCandidate> = (0..8)
        .map(|i| {
            candidate(
                &format!("/cmd-{i}"),
                &format!("/cmd-{i}"),
                &format!("Command {i}"),
                "[cmd]",
            )
        })
        .collect();
    past_window.push(candidate(
        "/review",
        "/review",
        "Code review skill",
        "[skill]",
    ));

    let cases = [
        SourceTagCase {
            name: "homogeneous_tags",
            nerd: false,
            prefix: '@',
            candidates: vec![
                candidate("src/main.rs", "@src/main.rs", "Entry point", "[file]"),
                candidate("src/lib.rs", "@src/lib.rs", "Library root", "[file]"),
            ],
        },
        SourceTagCase {
            name: "distinct_tag_past_window",
            nerd: false,
            prefix: '/',
            candidates: past_window,
        },
        SourceTagCase {
            name: "nerd_icons",
            nerd: true,
            prefix: '/',
            candidates: vec![
                candidate("/help", "/help", "Show help", "[cmd]"),
                candidate("/review", "/review", "Code review skill", "[skill]"),
            ],
        },
    ];

    let sections = cases.into_iter().map(|case| {
        let mut cfg = TuiConfig {
            show_welcome: false,
            ..TuiConfig::default()
        };
        if case.nerd {
            cfg.glyphs.search = "\u{f002}".to_owned();
        }
        let mut app = test_app().with_tui_config(cfg);
        app.set_active_trigger(Some(ActiveTrigger {
            prefix: case.prefix,
            start_byte: 0,
            end_byte: 1,
            query: String::new(),
            candidates: case.candidates,
            selected: 0,
            scroll_offset: Cell::new(0),
        }));

        (case.name, render_snapshot(&app, 100, 24))
    });

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_completion_popup_highlights_selected_row_source_tag() {
    let mut app = test_app();
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates: vec![
            candidate("/help", "/help", "Show help", "[cmd]"),
            candidate("/review", "/review", "Code review skill", "[skill]"),
        ],
        selected: 0,
        scroll_offset: Cell::new(0),
    }));

    let buf = render_buffer(&app, 100, 24);
    let selected_style = app.theme().overlay.selected;
    let muted_style = app.theme().chrome.muted;

    let selected_y = (0..buf.area.height)
        .find(|&y| row_text(&buf, y).contains("› [cmd]"))
        .expect("selected completion row");
    let selected_line = row_text(&buf, selected_y);
    let tag = "[cmd]";
    let tag_x = u16::try_from(selected_line.find(tag).expect("source tag on selected row"))
        .expect("column fits in u16");
    let tag_len = u16::try_from(tag.len()).expect("tag length fits in u16");
    for offset in 0..tag_len {
        let cell_style = buf[(tag_x + offset, selected_y)].style();
        assert_eq!(
            cell_style.fg, selected_style.fg,
            "selected row source_tag fg at offset {offset} should match overlay.selected"
        );
        assert_eq!(
            cell_style.bg, selected_style.bg,
            "selected row source_tag bg at offset {offset} should match overlay.selected"
        );
        assert_eq!(
            cell_style.add_modifier, selected_style.add_modifier,
            "selected row source_tag modifiers at offset {offset} should match overlay.selected"
        );
    }

    let unselected_y = (0..buf.area.height)
        .find(|&y| {
            let line = row_text(&buf, y);
            line.contains("  [skill]") && !line.contains("› [skill]")
        })
        .expect("unselected completion row");
    let unselected_line = row_text(&buf, unselected_y);
    let unselected_tag_x = u16::try_from(
        unselected_line
            .find("[skill]")
            .expect("source tag on unselected row"),
    )
    .expect("column fits in u16");
    let unselected_cell_style = buf[(unselected_tag_x, unselected_y)].style();
    assert_eq!(
        unselected_cell_style.fg, muted_style.fg,
        "unselected row source_tag fg should match chrome.muted"
    );
    assert_ne!(
        unselected_cell_style.bg, selected_style.bg,
        "unselected row source_tag should not use overlay.selected bg"
    );
}

#[test]
fn render_completion_popup_scroll_indicator_and_stable_columns() {
    let candidates = (0..10)
        .map(|idx| {
            let text = if idx == 9 {
                "/very-long-command-name".to_owned()
            } else {
                format!("/c{idx}")
            };
            candidate(&text[1..], &text, &format!("Description {idx}"), "[cmd]")
        })
        .collect();
    let trigger = ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates,
        selected: 0,
        scroll_offset: Cell::new(0),
    };

    let mut app = test_app();
    app.set_active_trigger(Some(trigger));
    let top_buf = render_buffer(&app, 80, 18);
    let top_screen = buffer_text(&top_buf);
    assert!(
        top_screen.contains(" 1/10↓ ") && !top_screen.contains("↑1/10↓"),
        "expected top-boundary indicator in:\n{top_screen}"
    );
    let (desc0_x, _) = find_text(&top_buf, "Description 0");

    for _ in 0..7 {
        _ = app.handle_key(key(KeyCode::Down));
        _ = render_buffer(&app, 80, 18);
    }
    let mid_buf = render_buffer(&app, 80, 18);
    let mid_screen = buffer_text(&mid_buf);
    assert!(
        mid_screen.contains(" ↑8/10↓ "),
        "expected middle indicator in:\n{mid_screen}"
    );
    let (desc7_x, _) = find_text(&mid_buf, "Description 7");
    assert_eq!(
        desc0_x, desc7_x,
        "description column must stay stable across scroll positions"
    );

    _ = app.handle_key(key(KeyCode::Down));
    _ = render_buffer(&app, 80, 18);
    _ = app.handle_key(key(KeyCode::Down));
    let end_buf = render_buffer(&app, 80, 18);
    let end_screen = buffer_text(&end_buf);
    assert!(
        end_screen.contains(" ↑10/10 ") && !end_screen.contains("↑10/10↓"),
        "expected end-boundary indicator in:\n{end_screen}"
    );
}

#[test]
fn render_completion_popup_clamps_visible_rows_on_short_viewport() {
    let candidates = (0..6)
        .map(|idx| candidate(&format!("c{idx}"), &format!("/c{idx}"), "Desc", "[cmd]"))
        .collect();
    let mut trigger = ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates,
        selected: 5,
        scroll_offset: Cell::new(0),
    };

    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input];
    let mut app = test_app().with_tui_config(cfg);
    app.set_active_trigger(Some(trigger.clone()));

    // Total viewport height 7 leaves 4 rows above the 3-row input box (1 border + 3 visible rows),
    // which is smaller than MAX_COMPLETION_ROWS (8) while still overflowing 6 candidates.
    let buf = render_buffer(&app, 80, 7);
    let screen = buffer_text(&buf);
    assert!(
        screen.contains("› /c5"),
        "selected last candidate must stay visible on short viewport:\n{screen}"
    );
    assert!(
        screen.contains(" ↑6/6 "),
        "overflow indicator must render when viewport clamps visible rows:\n{screen}"
    );

    trigger.select_next();
    app.set_active_trigger(Some(trigger));
    let wrapped_buf = render_buffer(&app, 80, 7);
    let wrapped_screen = buffer_text(&wrapped_buf);
    assert!(
        wrapped_screen.contains("› /c0") && wrapped_screen.contains(" 1/6↓ "),
        "wrapping to first candidate on short viewport must reset to top boundary:\n{wrapped_screen}"
    );
}

#[test]
fn render_completion_popup_renders_top_divider_above_candidates() {
    for (preset, divider, expected_row) in
        [("default", "────", "› /help"), ("ascii", "----", "> /help")]
    {
        let preset_table = load_builtin_tui_preset(preset).expect("built-in preset");
        let cfg = resolve_tui_config(None, Some(&preset_table), &toml::Table::new())
            .expect("resolve built-in preset");
        let mut app = test_app().with_tui_config(cfg);
        type_text(&mut app, "/he");

        let buf = render_buffer(&app, 90, 24);
        let item_y = (0..buf.area.height)
            .find(|&y| row_text(&buf, y).contains(expected_row))
            .expect("completion row");
        assert!(
            item_y > 0,
            "{preset}: completion row must leave room for top divider"
        );
        let divider_row = row_text(&buf, item_y - 1);
        assert!(
            divider_row.contains(divider),
            "{preset}: expected top divider `{divider}` directly above completion row, got `{divider_row}`"
        );
    }
}

#[tokio::test]
async fn permission_overlay_displays_post_pre_tool_use_rewritten_arguments() {
    let dir = TempDir::new().expect("create temp dir");
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(EchoBashTool));

    let hooks = HookRunner::new(vec![
        HookConfig {
            event: HookEvent::PreToolUse,
            matchers: vec!["bash".into()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"updatedInput":{"command":"echo rewritten-safe"}}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        },
        HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: vec!["bash".into()],
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm shell"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        },
    ]);

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_rewrite",
            "bash",
            json!({ "command": "rm -rf /tmp/orig" }),
        ),
        text_turn("Done."),
    ]));
    let (perm_handler, mut perm_rx) = permission_channel();
    let agent = Agent::new(
        wire,
        Arc::new(tools),
        ToolContext::new(dir.path()),
        AgentConfig::new(TEST_MODEL),
    )
    .with_hooks(hooks)
    .with_permission_handler(perm_handler);

    let agent_task = tokio::spawn(async move {
        agent
            .run(vec![Message::user("run command")], RunOptions::default())
            .collect::<Vec<_>>()
            .await
    });

    let pending = perm_rx
        .recv()
        .await
        .expect("expected pending permission request");
    assert_eq!(pending.tool_name, "bash");
    assert_eq!(
        pending.arguments,
        json!({ "command": "echo rewritten-safe" })
    );
    assert_eq!(pending.reason.as_deref(), Some("confirm shell"));

    let mut app = test_app();
    app.enqueue_permission_request(pending);
    let rendered = render_snapshot(&app, 90, 16);
    assert!(rendered.contains("echo rewritten-safe"));
    assert!(!rendered.contains("rm -rf /tmp/orig"));
    assert_snapshot!(rendered);

    app.handle_key(key('y'));
    let events = agent_task.await.expect("agent task completed");
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolCallStart { id, name, arguments, summary }
            if id == "call_rewrite"
                && name == "bash"
                && *arguments == json!({ "command": "echo rewritten-safe" })
                && summary.as_deref() == Some("echo rewritten-safe")
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::ToolResult { call_id, content, is_error, .. }
            if call_id == "call_rewrite" && !*is_error && content == "ran:echo rewritten-safe"
    )));
}

#[test]
fn render_input_overlay_scrolls_horizontally_and_places_cursor() {
    let mut app = test_app();
    app.open_overlay(Overlay::input("Tag"));
    type_text(&mut app, "0123456789abcdefghijklmnopqrstuvwxyzABCD");

    let (buf, cursor) = super::render_frame(&app, 24, 12);
    let screen = crate::test_support::buffer_text(&buf);
    assert!(
        screen.contains("ABCD"),
        "tail of long input must remain visible:\n{screen}"
    );
    assert!(
        !screen.contains("0123"),
        "head of long input must scroll off left edge:\n{screen}"
    );
    let cursor_row = row_text(&buf, cursor.y);
    assert!(
        cursor_row.contains("ABCD"),
        "cursor y={} must sit on the input overlay row, got {cursor_row:?}",
        cursor.y
    );

    app.handle_key(key(KeyCode::Home));
    let (buf_home, cursor_home) = super::render_frame(&app, 24, 12);
    let screen_home = crate::test_support::buffer_text(&buf_home);
    assert!(
        screen_home.contains("0123"),
        "moving cursor Home must reveal head of input:\n{screen_home}"
    );
    assert_eq!(cursor_home.y, cursor.y);
    assert!(cursor_home.x < cursor.x);
}

struct EchoBashTool;

#[async_trait::async_trait]
impl ox_core::tools::Tool for EchoBashTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "bash".into(),
            description: "echo bash command".into(),
            input_schema: serde_json::json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("command".into()),
        }
    }

    async fn execute(
        &self,
        _ctx: &ox_core::tools::ToolContext,
        input: serde_json::Value,
    ) -> Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        let cmd = input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        Ok(ox_core::tools::ToolOutput::ok(format!("ran:{cmd}")))
    }
}

fn candidate(
    label: &str,
    insert_text: &str,
    description: &str,
    source_tag: &'static str,
) -> TriggerCandidate {
    TriggerCandidate {
        label: label.to_owned(),
        insert_text: insert_text.to_owned(),
        description: description.to_owned(),
        source_tag,
    }
}

#[test]
fn permission_overlay_sanitizes_session_rule_escape_sequences() {
    let mut app = test_app();
    let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "plugin\x1b[31m-tool\x1b[0m\tname",
        serde_json::json!({}),
        Some("Run tool".into()),
        reply_tx,
    ));

    let screen = render_to_string(&app, 80, 14);
    assert!(
        !screen.chars().any(|c| c.is_control() && c != '\n'),
        "permission overlay must not emit control chars:\n{screen}"
    );
    assert!(
        screen.contains("Session rule: plugin-tool    name"),
        "sanitized session rule expected in:\n{screen}"
    );
}

#[test]
fn completion_and_overlays_sanitize_untrusted_entries() {
    let mut app = test_app();
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates: vec![candidate(
            "cmd",
            "/run\x1b[31m\tcmd\x1b[0m",
            "desc\x1b]0;osc\x07\ttext",
            "[cmd]",
        )],
        selected: 0,
        scroll_offset: Cell::new(0),
    }));
    let completion = render_to_string(&app, 100, 14);
    assert!(
        !completion.chars().any(|c| c.is_control() && c != '\n'),
        "completion popup must not emit control chars:\n{completion}"
    );
    assert!(
        completion.contains("/run    cmd  desc    text"),
        "sanitized completion row expected in:\n{completion}"
    );

    app.set_active_trigger(None);
    app.open_overlay(Overlay::palette(
        "Commands",
        vec![crate::input::overlay::PaletteEntry {
            name: "/pal\x1b[31m\tcmd\x1b[0m".into(),
            description: "pal\x1b]0;pwn\x07\tdesc".into(),
            shortcut: Some("Ctrl+P\x1b[32m".into()),
            target: crate::input::overlay::PaletteTarget::SlashCommand("help".into()),
        }],
    ));
    let palette = render_to_string(&app, 100, 14);
    assert!(
        !palette.chars().any(|c| c.is_control() && c != '\n'),
        "palette overlay must not emit control chars:\n{palette}"
    );
    assert!(
        palette.contains("/pal    cmd  pal    desc  [Ctrl+P]"),
        "sanitized palette row expected in:\n{palette}"
    );

    app.open_overlay(Overlay::select(
        concat!("Pick\x1b[31m", "\tTitle\x1b[0m"),
        vec!["item\x1b[31m\tone\x1b[0m".into()],
    ));
    let select = render_to_string(&app, 80, 14);
    assert!(
        !select.chars().any(|c| c.is_control() && c != '\n'),
        "select overlay must not emit control chars:\n{select}"
    );
    assert!(
        select.contains("Pick    Title"),
        "sanitized overlay title expected in:\n{select}"
    );
    assert!(
        select.contains("item    one"),
        "sanitized select row expected in:\n{select}"
    );

    let mut inspector = crate::input::inspector::InspectorState::new(
        "Inspector",
        "empty",
        vec![crate::input::inspector::InspectorItem {
            id: "row-1".into(),
            depth: 0,
            status: crate::input::inspector::InspectorStatus::Warn,
            name: "plug\x1b[31m\tin\x1b[0m".into(),
            tag: Some("v1\x1b]0;x\x07.0".into()),
            summary: "sum\x1b[33m\tmary\x1b[0m".into(),
            details: vec!["detail\x1bP+q\x1b\\\tline".into()],
            actions: Vec::new(),
        }],
        Vec::new(),
    );
    assert!(inspector.toggle_expand_selected());
    app.open_overlay(Overlay::inspector(inspector));
    let inspector_screen = render_to_string(&app, 100, 14);
    assert!(
        !inspector_screen
            .chars()
            .any(|c| c.is_control() && c != '\n'),
        "inspector overlay must not emit control chars:\n{inspector_screen}"
    );
    assert!(
        inspector_screen.contains("plug    in v1.0  sum    mary"),
        "sanitized inspector row expected in:\n{inspector_screen}"
    );
    assert!(
        inspector_screen.contains("detail    line"),
        "sanitized inspector detail expected in:\n{inspector_screen}"
    );
}

#[test]
fn permission_overlay_scrolls_long_arguments_with_fixed_controls() {
    let mut app = test_app();
    let long_lines = (1..=18)
        .map(|i| format!("arg_line_{i:02}: value_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.open_overlay(Overlay::permission(
        "Permission Required",
        format!("Allow tool `bash` to run?\n\n{long_lines}"),
        true,
        Some("bash: cargo test".into()),
    ));

    let initial = render_to_string(&app, 90, 13);
    assert!(initial.contains("arg_line_01: value_01"));
    assert!(initial.contains("arg_line_02: value_02"));
    assert!(
        !initial.contains("arg_line_03: value_03"),
        "4-row body should show heading, blank line, and first two arg lines:\n{initial}"
    );
    assert!(
        initial.contains("↑/↓ scroll") && initial.contains("↓ 1-4/"),
        "overflowing approval modal should show 4-row scroll indicator:\n{initial}"
    );
    assert!(initial.contains("Session rule: bash: cargo test"));
    assert!(initial.contains("[y] Allow once"));
    assert!(initial.contains("[d] Deny in this session"));

    _ = app.handle_key(key(KeyCode::PageDown));
    let after_one_page = render_to_string(&app, 90, 13);
    assert!(
        after_one_page.contains("arg_line_03: value_03"),
        "single PageDown must advance by visible body height (4) without skipping rows:\n{after_one_page}"
    );
    assert!(
        after_one_page.contains("↑↓ 5-8/"),
        "PageDown from 1-4 should land cleanly on 5-8:\n{after_one_page}"
    );

    for _ in 0..5 {
        _ = app.handle_key(key(KeyCode::PageDown));
    }
    let scrolled_end = render_to_string(&app, 90, 16);
    assert!(
        scrolled_end.contains("arg_line_18: value_18"),
        "scrolling down should reveal the tail of the approval arguments:\n{scrolled_end}"
    );
    assert!(
        scrolled_end.contains("↑ "),
        "scroll indicator at bottom should show upward arrow:\n{scrolled_end}"
    );
    assert!(
        scrolled_end.contains("Session rule: bash: cargo test")
            && scrolled_end.contains("[y] Allow once"),
        "decision controls must remain fixed at the bottom while scrolled:\n{scrolled_end}"
    );

    _ = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 10,
        row: 10,
        modifiers: KeyModifiers::NONE,
    });
    let after_wheel_up = render_to_string(&app, 90, 16);
    assert!(
        after_wheel_up.contains("↑↓ "),
        "mouse wheel up from bottom should scroll into middle range:\n{after_wheel_up}"
    );
}

#[test]
fn permission_overlay_preserves_arguments_after_html_like_reason() {
    let mut app = test_app();
    let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "echo visible-after-html" }),
        Some("<div>Review command</div>".into()),
        reply_tx,
    ));

    let rendered = render_to_string(&app, 90, 16);
    assert!(
        rendered.contains("command: echo visible-after-html"),
        "HTML-like hook reason must not hide formatted arguments:\n{rendered}"
    );
}

#[test]
fn permission_overlay_preserves_multiline_and_multikey_argument_lines() {
    let mut app = test_app();
    let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({
            "command": "echo first\necho second",
            "timeout": 30
        }),
        None,
        reply_tx,
    ));

    let rendered = render_to_string(&app, 90, 18);
    assert!(
        rendered.contains("command: echo first"),
        "missing first command line:\n{rendered}"
    );
    assert!(
        rendered.contains("echo second"),
        "missing second command line:\n{rendered}"
    );
    assert!(
        rendered.contains("timeout: 30"),
        "missing separate timeout line:\n{rendered}"
    );
    assert!(
        !rendered.contains("secondtimeout"),
        "newlines between argument lines must not be stripped:\n{rendered}"
    );
}

#[test]
fn searchable_overlays_place_cursor_on_search_bar_for_select_and_palette() {
    let mut app = test_app();
    app.open_overlay(Overlay::select(
        "Select Model",
        vec!["alpha".into(), "beta".into(), "gamma".into()],
    ));
    let (buf, empty_cursor) = render_frame(&app, 80, 16);
    let search_y = (0..buf.area.height)
        .find(|&y| row_text(&buf, y).contains("Type to filter..."))
        .expect("select search row");
    let search_row = row_text(&buf, search_y);
    let query_start_x = u16::try_from(
        search_row[..search_row.find("Type to filter...").expect("placeholder")].width(),
    )
    .expect("x fits in u16");
    assert_eq!(
        empty_cursor,
        Position::new(query_start_x, search_y),
        "Select overlay should place cursor at start of search bar when query is empty"
    );

    type_text(&mut app, "alp");
    let (typed_buf, typed_cursor) = render_frame(&app, 80, 16);
    let typed_search_y = (0..typed_buf.area.height)
        .find(|&y| row_text(&typed_buf, y).contains("alp"))
        .expect("filtered select search row");
    assert_eq!(
        typed_cursor,
        Position::new(query_start_x + 3, typed_search_y),
        "Select overlay should advance cursor with typed query"
    );

    app.handle_key(key(KeyCode::Left));
    let (_, moved_cursor) = render_frame(&app, 80, 16);
    assert_eq!(
        moved_cursor,
        Position::new(query_start_x + 2, typed_search_y),
        "Select overlay cursor should follow Left arrow inside query"
    );

    let mut palette_app = test_app();
    palette_app.open_overlay(Overlay::palette(
        "Command Palette",
        vec![
            PaletteEntry {
                name: "/help".into(),
                description: "Show help".into(),
                shortcut: None,
                target: PaletteTarget::SlashCommand("help".into()),
            },
            PaletteEntry {
                name: "/clear".into(),
                description: "Clear transcript".into(),
                shortcut: None,
                target: PaletteTarget::SlashCommand("clear".into()),
            },
        ],
    ));
    let (pbuf, p_empty_cursor) = render_frame(&palette_app, 80, 16);
    let p_search_y = (0..pbuf.area.height)
        .find(|&y| row_text(&pbuf, y).contains("Type to filter..."))
        .expect("palette search row");
    let p_row = row_text(&pbuf, p_search_y);
    let p_start_x =
        u16::try_from(p_row[..p_row.find("Type to filter...").expect("placeholder")].width())
            .expect("x fits in u16");
    assert_eq!(
        p_empty_cursor,
        Position::new(p_start_x, p_search_y),
        "Palette overlay should place cursor at start of search bar when query is empty"
    );

    type_text(&mut palette_app, "clear");
    let (p_typed_buf, p_typed_cursor) = render_frame(&palette_app, 80, 16);
    let p_typed_search_y = (0..p_typed_buf.area.height)
        .find(|&y| row_text(&p_typed_buf, y).contains("clear"))
        .expect("filtered palette search row");
    assert_eq!(
        p_typed_cursor,
        Position::new(p_start_x + 5, p_typed_search_y),
        "Palette overlay should advance cursor with typed query"
    );

    // Overflowing wide CJK query scrolls horizontally so cursor stays inside inner area without
    // landing on an ellipsis.
    let mut cjk_app = test_app();
    cjk_app.open_overlay(Overlay::select("Select", vec!["item".into()]));
    type_text(&mut cjk_app, "你好世界测试查询溢出");
    let (cjk_buf, cjk_cursor) = render_frame(&cjk_app, 20, 16);
    let cjk_row = row_text(&cjk_buf, cjk_cursor.y);
    assert!(
        cjk_row.contains('溢') && cjk_row.contains('出') && !cjk_row.contains('…'),
        "overflowing search query should scroll horizontally to show the active tail: {cjk_row:?}"
    );
    assert!(
        cjk_cursor.x < 18,
        "cursor must stay inside overlay inner width, got x={}",
        cjk_cursor.x
    );
}

#[test]
fn permission_overlay_renders_keys_guarded_hint_and_restores_hotkeys_after_expiry() {
    assert_guarded_permission_overlay_render(
        "bash",
        json!({ "command": "cargo test" }),
        "Permission Required (keys guarded)",
        "Permission Required (y/a/n/d · Esc cancel)",
        &[(
            "[y] Allow once",
            HitTarget::PermissionButton(PermissionChoice::AllowOnce),
            true,
        )],
    );
}

#[test]
fn exit_plan_mode_overlay_renders_keys_guarded_hint_and_restores_hotkeys_after_expiry() {
    assert_guarded_permission_overlay_render(
        EXIT_PLAN_MODE_TOOL_NAME,
        json!({ "summary": "Ready to implement" }),
        "Exit Plan Mode (keys guarded)",
        "Exit Plan Mode (y/n · Esc cancel)",
        &[
            ("[y] Exit Plan", HitTarget::ConfirmButton(true), false),
            ("[n] Stay in Plan", HitTarget::ConfirmButton(false), true),
        ],
    );
}

fn assert_guarded_permission_overlay_render(
    tool_name: &str,
    arguments: Value,
    guarded_title: &str,
    unlocked_title: &str,
    buttons: &[(&str, HitTarget, bool)],
) {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let _reply_rx = enqueue_permission(&mut app, tool_name, arguments);

    let guarded_buf = render_buffer(&app, 90, 16);
    let guarded_screen = render_to_string(&app, 90, 16);
    assert!(
        guarded_screen.contains(guarded_title),
        "expected guarded title hint {guarded_title:?}:\n{guarded_screen}"
    );

    let positions: Vec<(u16, u16)> = buttons
        .iter()
        .map(|(label, expected_target, _)| {
            let (x, y) = find_text(&guarded_buf, label);
            assert_eq!(
                guarded_buf[(x, y)].style().fg,
                app.theme().chrome.muted.fg,
                "guarded button {label:?} should be dimmed with chrome.muted"
            );
            assert_eq!(
                app.hit_map().borrow().hit_test(x, y),
                Some(expected_target.clone()),
                "guarded button {label:?} mouse hit target must stay registered"
            );
            (x, y)
        })
        .collect();

    let t_unlock = t_open + PERMISSION_GUARD_WINDOW;
    app.set_task_clock_override(Some(t_unlock));
    assert!(app.expire_permission_guard(t_unlock));

    let unlocked_buf = render_buffer(&app, 90, 16);
    let unlocked_screen = render_to_string(&app, 90, 16);
    assert!(
        unlocked_screen.contains(unlocked_title),
        "expected normal hotkey hint {unlocked_title:?} after guard expiry:\n{unlocked_screen}"
    );
    for (&(label, _, selected), &(x, y)) in buttons.iter().zip(&positions) {
        let expected_fg = if selected {
            app.theme().overlay.selected.fg
        } else {
            app.theme().overlay.item.fg
        };
        assert_eq!(
            unlocked_buf[(x, y)].style().fg,
            expected_fg,
            "unlocked button {label:?} should restore expected overlay style"
        );
    }
}

#[test]
fn inline_overlays_add_top_margin_above_transcript_and_drop_it_when_cramped() {
    for (label, overlay, expect_internal_padding) in sample_inline_overlays() {
        let mut app = app_with_filled_transcript();
        app.open_overlay(overlay);

        let normal_buf = render_buffer(&app, 90, 24);
        let (top_y, bottom_y) = rounded_box_bounds(&normal_buf, label);
        // Floating overlay keeps a 1-row gap above input_area.y when max_float_h > h.
        if top_y > 0 {
            let gap_row = row_text(&normal_buf, bottom_y + 1);
            assert!(
                gap_row.trim().is_empty(),
                "{label}: expected 1-row breathing gap between floating overlay and input, got {gap_row:?}"
            );
        }
        if expect_internal_padding {
            let top_inner = row_text(&normal_buf, top_y + 1);
            let bottom_inner = row_text(&normal_buf, bottom_y - 1);
            assert!(
                is_blank_boxed_row(&top_inner),
                "{label}: expected blank internal top padding row, got {top_inner:?}"
            );
            assert!(
                is_blank_boxed_row(&bottom_inner),
                "{label}: expected blank internal bottom padding row, got {bottom_inner:?}"
            );
        }

        // At exact flush height (overlay_h + 3 input rows), the floating overlay drops its 1-row
        // bottom gap and sits flush against input_area.y with top_y == 0. Permission modals scale
        // proportionally with viewport height down to their 10-row floor (6 fixed + 4 body rows).
        let overlay_h = if label == "permission" {
            10
        } else {
            bottom_y - top_y + 1
        };
        let flush_total_h = overlay_h + 3;
        let cramped_buf = render_buffer(&app, 90, flush_total_h);
        let (cramped_top_y, cramped_bottom_y) = rounded_box_bounds(&cramped_buf, label);
        assert_eq!(
            cramped_top_y, 0,
            "{label}: cramped floating overlay must start at row 0"
        );
        assert_eq!(
            cramped_bottom_y + 1,
            flush_total_h - 3,
            "{label}: cramped floating overlay must anchor flush against input_area.y"
        );

        for tiny_h in 0..=6 {
            _ = render_buffer(&app, 90, tiny_h);
        }
    }
}

#[test]
fn confirm_overlay_margin_fit_boundary() {
    let mut app = app_with_filled_transcript();
    app.open_overlay(Overlay::confirm("Clear", "Discard history?"));

    // Confirm height is 5, with 3 input rows below input_area.y.
    // At height 8, max_float_h = 5 == h -> flush at input_area.y (top_y = 0, bottom_y = 4).
    let flush_buf = render_buffer(&app, 90, 8);
    let (flush_top_y, flush_bottom_y) = rounded_box_bounds(&flush_buf, "confirm flush");
    assert_eq!(flush_top_y, 0);
    assert_eq!(flush_bottom_y, 4);

    // At height 9, max_float_h = 6 > h -> 1-row gap above input_area.y (top_y = 0, bottom_y = 4).
    let gapped_buf = render_buffer(&app, 90, 9);
    let (gapped_top_y, gapped_bottom_y) = rounded_box_bounds(&gapped_buf, "confirm gapped");
    assert_eq!(gapped_top_y, 0);
    assert_eq!(gapped_bottom_y, 4);
    assert!(
        row_text(&gapped_buf, 5).trim().is_empty(),
        "expected 1-row gap above input at height 9"
    );
}

#[test]
fn overlay_top_margin_respects_preceding_slot_rules() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
    ];
    let mut app = app_with_filled_transcript()
        .with_statusline(StatusLineConfig::default())
        .with_tui_config(cfg);
    app.open_overlay(Overlay::confirm("Clear", "Discard history?"));

    // Floating overlay is bounded above by header_area.bottom() (row 1).
    let buf = render_buffer(&app, 90, 10);
    assert!(row_text(&buf, 0).contains("ox"));
    let (top_y, _) = rounded_box_bounds(&buf, "confirm below header");
    assert!(
        top_y >= 1,
        "floating overlay must not overlap header row 0, got top_y={top_y}"
    );
}

#[test]
fn scrollable_overlay_budgets_against_real_chrome() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
        LayoutSlot::Hints,
    ];
    let mut app = app_with_filled_transcript()
        .with_statusline(StatusLineConfig::default())
        .with_tui_config(cfg);
    app.set_statusline_lines(parse_ansi_lines(["model | 42%"]));
    app.set_input(
        indoc! {"
            draft line 1
            draft line 2
            draft line 3"
        }
        .to_owned(),
    );
    let long_body = (1..=20)
        .map(|n| format!("Line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.open_overlay(Overlay::info("Context", long_body, false));

    // At height 22: header (1) + input (5) + statusline (1) = 7 rows outside float bounds
    // (hints slot takes 0 rows when no tip is active), leaving max_float_h = 15 rows.
    let buf = render_buffer(&app, 90, 22);
    let (top_y, bottom_y) = rounded_box_bounds(&buf, "scrollable overlay");
    assert_eq!(top_y, 1);
    assert_eq!(bottom_y - top_y + 1, 15);
    assert!(row_text(&buf, 0).contains("ox"));
    assert!(row_text(&buf, bottom_y).contains("↓ 1-11/20"));
    assert!(row_text(&buf, 17).contains("draft line 1"));
    assert!(row_text(&buf, 19).contains("draft line 3"));
    assert!(row_text(&buf, 21).contains("model | 42%"));
}

#[test]
fn tall_overlays_preserve_multi_task_strip_and_top_margin_on_tall_viewport() {
    let long_info_body = (1..=45)
        .map(|n| format!("Info line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let long_permission_args = (1..=45)
        .map(|n| format!("arg_{n:02}=value_{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let cases = [
        (
            "info",
            Overlay::info("Context", long_info_body, false),
            0u16,
            34u16,
        ),
        (
            "permission",
            Overlay::permission(
                "Permission Required",
                formatdoc! {"
                    Allow `bash`?

                    {long_permission_args}"
                },
                true,
                Some("bash: cargo test".into()),
            ),
            15u16,
            18u16,
        ),
    ];

    for (label, overlay, expected_top, expected_height) in cases {
        let mut app = app_with_filled_transcript();
        for idx in 1..=3 {
            app.apply_team_event(spawn_subagent_event(
                &format!("worker-{idx}"),
                &format!("step {idx}"),
                TeammateState::Running,
            ));
        }
        app.open_overlay(overlay);

        let buf = render_buffer(&app, 90, 40);
        let (top_y, bottom_y) = rounded_box_bounds(&buf, label);
        assert_eq!(
            top_y, expected_top,
            "{label}: unexpected top row on tall viewport"
        );
        // Below input: input (3) + 3 task rows (3) = 6 rows -> anchor_y = 34.
        assert_eq!(
            bottom_y - top_y + 1,
            expected_height,
            "{label}: unexpected overlay height on tall viewport"
        );
        if label == "permission" {
            let right_col = buf.area.width - 1;
            let thumb_rows = ((top_y + 1)..bottom_y)
                .filter(|&row| buf[(right_col, row)].symbol() == "┃")
                .count();
            assert!(
                thumb_rows >= 1,
                "permission overlay should paint right-border scrollbar thumb"
            );
            let footer_row = row_text(&buf, bottom_y);
            assert!(
                footer_row.contains("↓ 1-12/47"),
                "expected permission scroll footer, got {footer_row:?}"
            );
        }
        for idx in 1..=3 {
            let row = 36 + idx;
            let task_row = row_text(&buf, row);
            assert!(
                task_row.contains(&format!("worker-{idx}")),
                "{label}: expected multi-row task strip entry worker-{idx} on row {row}, got {task_row:?}"
            );
        }
    }
}

#[test]
fn rendered_context_breakdown_places_total_used_inside_table_and_free_space_below_border() {
    let snapshot = SessionContextSnapshot {
        model: TEST_MODEL.to_owned(),
        provider: Some(TEST_PROVIDER.to_owned()),
        context_window: Some(100_000),
        latest_context_tokens: 40_000,
        auto_compact_threshold_pct: Some(80),
        compaction_threshold_tokens: Some(80_000),
        instructions_tokens: 4_000,
        skills_tokens: 1_000,
        tool_schema_tokens: 5_000,
        user_tokens: 6_000,
        assistant_tokens: 9_000,
        attachment_tokens: 3_000,
        ..SessionContextSnapshot::default()
    };
    let theme = Theme::default();
    let opts = MarkdownOptions::new(&theme).width(Some(80));

    let markdown = format_context_breakdown_markdown(&snapshot);
    let lines: Vec<String> = render_markdown(&markdown, &opts)
        .iter()
        .map(line_text)
        .collect();

    let rendered = lines.join("\n");
    let top_border_idx = lines
        .iter()
        .position(|line| line.starts_with('┌') && line.ends_with('┐'))
        .expect("table top border should render");
    let bottom_border_idx = lines
        .iter()
        .position(|line| line.starts_with('└') && line.ends_with('┘'))
        .expect("table bottom border should render");
    let total_used_idx = lines
        .iter()
        .position(|line| line.contains("Total used"))
        .expect("Total used row should render");
    let free_space_idx = lines
        .iter()
        .position(|line| line.contains("Free space:"))
        .expect("Free space summary should render");
    let total_used_line = &lines[total_used_idx];
    let separator_line = lines.get(bottom_border_idx + 1).map(String::as_str);
    let free_space_line = &lines[free_space_idx];

    assert!(
        top_border_idx < total_used_idx,
        "expected Total used below table top border ({top_border_idx}), got {total_used_idx}:\n{rendered}"
    );
    assert_eq!(
        total_used_idx + 1,
        bottom_border_idx,
        "expected Total used immediately above table bottom border ({bottom_border_idx}), got {total_used_idx}:\n{rendered}"
    );
    assert!(
        total_used_line.starts_with('│') && total_used_line.ends_with('│'),
        "expected Total used row enclosed by table borders, got: {total_used_line:?}"
    );
    assert_eq!(
        free_space_idx,
        bottom_border_idx + 2,
        "expected Free space two lines below table bottom border ({bottom_border_idx}), got {free_space_idx}:\n{rendered}"
    );
    assert_eq!(
        separator_line,
        Some(""),
        "expected blank separator line after table bottom border, got: {separator_line:?}"
    );
    assert!(
        !free_space_line.contains('│'),
        "expected Free space outside table borders, got: {free_space_line:?}"
    );
}

#[test]
fn render_input_overlay_sanitizes_controls_and_applies_item_style() {
    let mut app = test_app();
    let value = "val\x1b[31m\tue\x1b[0m\x07";
    app.open_overlay(Overlay::Input {
        title: "Rename".into(),
        value: value.into(),
        cursor: value.len(),
    });

    let buf = render_buffer(&app, 80, 14);
    let screen = render_to_string(&app, 80, 14);
    assert!(
        !screen.chars().any(|c| c.is_control() && c != '\n'),
        "input overlay must not emit control characters:\n{screen}"
    );
    let (col, row) = find_text(&buf, "val    ue");
    assert_eq!(
        buf[(col, row)].style().fg,
        app.theme().overlay.item.fg,
        "input overlay text should use theme.overlay.item"
    );
}

fn sample_inline_overlays() -> Vec<(&'static str, Overlay, bool)> {
    let long_args = (1..=18)
        .map(|i| format!("arg_{i:02}=value_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let inspector_items = ["alpha", "beta"]
        .into_iter()
        .map(|name| InspectorItem {
            id: name.into(),
            depth: 0,
            status: InspectorStatus::Ok,
            name: name.into(),
            tag: None,
            summary: "ready".into(),
            details: Vec::new(),
            actions: Vec::new(),
        })
        .collect();
    let info_body = formatdoc! {"
        Model: {TEST_MODEL}

        Tokens: 42%"
    };
    let permission_message = formatdoc! {"
        Allow `bash`?

        {long_args}"
    };
    vec![
        ("info", Overlay::info("Context", info_body, false), true),
        (
            "inspector",
            Overlay::inspector(InspectorState::new(
                "Plugins",
                "empty",
                inspector_items,
                Vec::new(),
            )),
            true,
        ),
        (
            "select",
            Overlay::select("Model", vec!["alpha".into(), "beta".into()]),
            false,
        ),
        (
            "confirm",
            Overlay::confirm("Clear", "Discard history?"),
            false,
        ),
        (
            "permission",
            Overlay::permission(
                "Permission Required",
                permission_message,
                true,
                Some("bash: cargo test".into()),
            ),
            false,
        ),
        (
            "palette",
            Overlay::palette(
                "Commands",
                vec![
                    PaletteEntry {
                        name: "/help".into(),
                        description: "Show help".into(),
                        shortcut: None,
                        target: PaletteTarget::SlashCommand("help".into()),
                    },
                    PaletteEntry {
                        name: "/clear".into(),
                        description: "Clear transcript".into(),
                        shortcut: None,
                        target: PaletteTarget::SlashCommand("clear".into()),
                    },
                ],
            ),
            false,
        ),
        ("input", Overlay::input("Tag"), false),
    ]
}

fn app_with_filled_transcript() -> App {
    let mut app = test_app();
    for i in 1..=8 {
        app.submit_user_message(format!("turn {i}"), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(formatdoc! {"
            reply line {i}a
            reply line {i}b"
        }));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
    }
    app
}

#[test]
fn permission_overlay_compact_small_modal_has_no_scroll_chrome() {
    let mut app = app_with_filled_transcript();
    app.open_overlay(Overlay::permission_with_arguments(
        "Permission Required",
        "Allow `bash` to run?",
        Some("command: cargo test".into()),
        true,
        Some("bash: cargo test".into()),
    ));

    let buf = render_buffer(&app, 90, 30);
    let (top_y, bottom_y) = rounded_box_bounds(&buf, "small permission");
    let right_col = buf.area.width - 1;
    let footer_row = row_text(&buf, bottom_y);

    assert!(
        ((top_y + 1)..bottom_y).all(|row| buf[(right_col, row)].symbol() == "│"),
        "non-overflowing permission modal must not paint scrollbar thumb"
    );
    assert!(
        !footer_row.contains("scroll") && !footer_row.contains('↓') && !footer_row.contains('↑'),
        "non-overflowing permission modal must omit scroll footer: {footer_row:?}"
    );
}

fn long_permission_overlay() -> Overlay {
    let long_args = (1..=45)
        .map(|n| format!("arg_{n:02}: value_{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    Overlay::permission_with_arguments(
        "Permission Required",
        "Allow `bash` to run?",
        Some(long_args),
        true,
        Some("bash: cargo test".into()),
    )
}

#[test]
fn permission_overlay_scales_across_terminal_heights() {
    // Viewport height scaling: tall (40) caps at 18, medium (28) scales to 60% of float height,
    // tiny (13) preserves the MIN_CONFIRM_BODY_LINES floor (6 fixed + 4 body = 10) and falls back
    // to unpinned scrolling because pinned header (2) + MIN_SCROLLABLE_ARG_ROWS (3) > 4.
    for (label, term_h, expected_h, expected_footer) in [
        ("tall", 40u16, 18u16, "↓ 1-10/45"),
        ("medium", 28, 15, "↓ 1-7/45"),
        ("tiny", 13, 10, "↓ 1-4/47"),
    ] {
        let mut app = app_with_filled_transcript();
        app.open_overlay(long_permission_overlay());
        let buf = render_buffer(&app, 90, term_h);
        let (top_y, bottom_y) = rounded_box_bounds(&buf, label);
        assert_eq!(
            bottom_y - top_y + 1,
            expected_h,
            "{label}: unexpected permission modal height on term_h={term_h}"
        );
        let footer = row_text(&buf, bottom_y);
        assert!(
            footer.contains(expected_footer),
            "{label}: expected {expected_footer:?} in {footer:?}"
        );
    }
}

#[test]
fn permission_overlay_scrolls_with_keys_and_wheel_while_pinning_header() {
    let mut app = app_with_filled_transcript();
    app.open_overlay(long_permission_overlay());
    let focused_fg = app.theme().chrome.border_focused.fg;

    let buf_top = render_buffer(&app, 90, 40);
    let (top_y, bottom_y) = rounded_box_bounds(&buf_top, "scroll top");
    let right_col = buf_top.area.width - 1;
    let arg_track_start = top_y + 3;
    let arg_track_end = bottom_y - 5;
    let thumb_positions = |buf: &ratatui::buffer::Buffer| -> Vec<u16> {
        ((top_y + 1)..bottom_y)
            .filter(|&row| buf[(right_col, row)].symbol() == "┃")
            .collect()
    };
    let top_thumb = thumb_positions(&buf_top);
    assert_eq!(
        top_thumb.first().copied(),
        Some(arg_track_start),
        "scrollbar thumb must start below the 2 pinned header rows"
    );
    assert!(
        top_thumb
            .iter()
            .all(|&row| (arg_track_start..=arg_track_end).contains(&row)),
        "top thumb must stay inside argument viewport ({arg_track_start}..={arg_track_end}): {top_thumb:?}"
    );
    assert_eq!(
        buf_top[(right_col, top_thumb[0])].fg,
        focused_fg.unwrap_or_default()
    );
    assert!(
        row_text(&buf_top, top_y + 1).contains("Allow bash to run?"),
        "context header must sit on first inner row"
    );

    let footer_top = row_text(&buf_top, bottom_y);
    assert!(footer_top.contains("↓ 1-10/45"), "{footer_top:?}");
    let indicator_byte = footer_top.find("↓ 1-10/45").expect("indicator present");
    let indicator_cell_col = u16::try_from(footer_top[..indicator_byte].chars().count())
        .expect("indicator column fits in u16");
    assert_eq!(
        buf_top[(indicator_cell_col, bottom_y)].fg,
        focused_fg.unwrap_or_default(),
        "scroll indicator must use focused border style"
    );

    app.handle_key(key('j'));
    let buf_after_j = render_buffer(&app, 90, 40);
    assert!(row_text(&buf_after_j, bottom_y).contains("↑↓ 2-11/45"));
    assert!(row_text(&buf_after_j, top_y + 1).contains("Allow bash to run?"));
    app.handle_key(key('k'));
    let buf_after_k = render_buffer(&app, 90, 40);
    assert!(row_text(&buf_after_k, bottom_y).contains("↓ 1-10/45"));

    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 10,
        row: top_y + 2,
        modifiers: KeyModifiers::NONE,
    });
    let buf_after_wheel = render_buffer(&app, 90, 40);
    assert!(row_text(&buf_after_wheel, bottom_y).contains("↑↓ 4-13/45"));

    for _ in 0..6 {
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    }
    let buf_bottom = render_buffer(&app, 90, 40);
    let bottom_thumb = thumb_positions(&buf_bottom);
    assert_eq!(
        bottom_thumb.last().copied(),
        Some(arg_track_end),
        "bottom thumb must end at the last argument row without bleeding into footer"
    );
    assert!(
        bottom_thumb
            .iter()
            .all(|&row| (arg_track_start..=arg_track_end).contains(&row)),
        "bottom thumb must stay inside argument viewport ({arg_track_start}..={arg_track_end}): {bottom_thumb:?}"
    );
    assert!(
        row_text(&buf_bottom, top_y + 1).contains("Allow bash to run?"),
        "context header must stay pinned when scrolled to the bottom"
    );
    assert!(row_text(&buf_bottom, bottom_y).contains("↑ 36-45/45"));
    assert!(
        ((top_y + 3)..bottom_y).any(|row| row_text(&buf_bottom, row).contains("arg_45: value_45")),
        "permission arguments must not be truncated when scrolled to bottom"
    );
}

#[test]
fn permission_overlay_ascii_mode_paints_hash_thumb_below_pinned_header() {
    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg =
        resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new()).expect("ascii config");
    let mut ascii_app = app_with_filled_transcript().with_tui_config(ascii_cfg);
    ascii_app.open_overlay(long_permission_overlay());
    let ascii_buf = render_buffer(&ascii_app, 90, 40);
    let ascii_top_y = (0..ascii_buf.area.height)
        .find(|&row| row_text(&ascii_buf, row).starts_with('+'))
        .expect("ascii border top");
    let ascii_bottom_y = (ascii_top_y + 1..ascii_buf.area.height)
        .find(|&row| row_text(&ascii_buf, row).starts_with('+'))
        .expect("ascii border bottom");
    let ascii_right_col = ascii_buf.area.width - 1;
    assert_eq!(ascii_buf[(ascii_right_col, ascii_top_y + 1)].symbol(), "|");
    assert_eq!(ascii_buf[(ascii_right_col, ascii_top_y + 2)].symbol(), "|");
    assert_eq!(
        ascii_buf[(ascii_right_col, ascii_top_y + 3)].symbol(),
        "#",
        "ASCII permission overlay should paint `#` scrollbar thumb below pinned header"
    );
    assert!(
        row_text(&ascii_buf, ascii_bottom_y).contains("v 1-10/45"),
        "ASCII permission overlay should render `v` indicator"
    );
}

#[test]
fn inspector_overlay_row_styles_separate_titles_status_and_full_row_selection() {
    let mut app = test_app();
    let item = |id: &str, depth: u8, status: InspectorStatus, name: &str| InspectorItem {
        id: id.into(),
        depth,
        status,
        name: name.into(),
        tag: None,
        summary: "summary".into(),
        details: Vec::new(),
        actions: Vec::new(),
    };
    let inspector = InspectorState::new(
        "Inspector",
        "empty",
        vec![
            item("sel", 0, InspectorStatus::Warn, "SelectedTop"),
            item("ok0", 0, InspectorStatus::Ok, "TopOk"),
            item("pend0", 0, InspectorStatus::Pending, "TopPending"),
            item("ok1", 1, InspectorStatus::Ok, "ChildOk"),
            item("warn1", 1, InspectorStatus::Warn, "ChildWarn"),
            item("err0", 0, InspectorStatus::Error, "TopError"),
        ],
        Vec::new(),
    );
    app.open_overlay(Overlay::inspector(inspector));

    let buf = render_buffer(&app, 100, 18);
    let theme = app.theme();
    let bold_item = theme
        .overlay
        .item
        .add_modifier(ratatui::style::Modifier::BOLD);

    let (sel_col, sel_row) = find_text(&buf, "SelectedTop");
    assert_cell_style(
        &buf[(sel_col, sel_row)],
        theme.overlay.selected,
        "inspector",
        "selected row title",
    );
    let (ok0_col, ok0_row) = find_text(&buf, "TopOk");
    assert_cell_style(
        &buf[(ok0_col, ok0_row)],
        bold_item,
        "inspector",
        "depth 0 ok",
    );
    let (pend_col, pend_row) = find_text(&buf, "TopPending");
    assert_cell_style(
        &buf[(pend_col, pend_row)],
        bold_item,
        "inspector",
        "depth 0 pending",
    );
    let (ok1_col, ok1_row) = find_text(&buf, "ChildOk");
    assert_cell_style(
        &buf[(ok1_col, ok1_row)],
        theme.overlay.item,
        "inspector",
        "depth 1 ok",
    );
    let (warn1_col, warn1_row) = find_text(&buf, "ChildWarn");
    assert_cell_style(
        &buf[(warn1_col, warn1_row)],
        theme.tool.running,
        "inspector",
        "depth 1 warn",
    );
    let (err_col, err_row) = find_text(&buf, "TopError");
    assert_cell_style(
        &buf[(err_col, err_row)],
        theme.tool.error,
        "inspector",
        "error row",
    );
}
