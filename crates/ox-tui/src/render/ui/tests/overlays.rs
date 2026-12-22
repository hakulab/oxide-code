use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
use futures_util::StreamExt as _;
use insta::assert_snapshot;
use ox_core::agent::{Agent, AgentConfig, AgentEvent, RunOptions};
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use ox_core::message::Message;
use ox_core::test_support::{ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, text_turn, tool_call_turn};
use ox_core::tools::{EXIT_PLAN_MODE_TOOL_NAME, ToolContext, ToolRegistry};
use ratatui::layout::Position;
use serde_json::json;
use tempfile::TempDir;
use unicode_width::UnicodeWidthStr as _;

use super::{
    key, render_buffer, render_frame, render_snapshot, render_snapshot_matrix, render_to_string,
    row_text, test_app, type_text,
};
use crate::app::{App, PERMISSION_GUARD_WINDOW};
use crate::input::overlay::{Overlay, PaletteEntry, PaletteTarget, PermissionChoice};
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::permissions::{PendingPermissionRequest, permission_channel};
use crate::render::hit_map::HitTarget;
use crate::style::config::{TuiConfig, load_builtin_tui_preset, resolve_tui_config};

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
fn render_palette_overlay_and_markdown_help_entry() {
    let mut app = test_app();
    type_text(&mut app, "/help");
    app.handle_key(key(KeyCode::Enter));

    let help_rendered = render_to_string(&app, 90, 90);
    assert!(help_rendered.contains("Slash Commands"));
    assert!(help_rendered.contains("Keybindings"));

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
        let after_marker = palette_item_row.find('>').expect("palette selected marker") + 1;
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
            selected_prefix: "│ >  ",
            unselected_prefix: "│    ",
        },
        AlignCase {
            name: "completion",
            setup: |app| {
                app.handle_key(key(KeyCode::Char('/')));
            },
            selected_prefix: "> /",
            unselected_prefix: "  /",
        },
    ];

    for case in cases {
        let mut app = test_app();
        (case.setup)(&mut app);

        let rendered = render_to_string(&app, 100, 24);
        let entry_lines: Vec<&str> = rendered
            .lines()
            .filter(|line| {
                line.contains(case.selected_prefix) || line.contains(case.unselected_prefix)
            })
            .collect();
        assert!(
            entry_lines.len() >= 2,
            "{}: expected multiple rows, got:\n{rendered}",
            case.name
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
        let mut cfg = TuiConfig::default();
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
    }));

    let buf = render_buffer(&app, 100, 24);
    let selected_style = app.theme().overlay.selected;
    let muted_style = app.theme().chrome.muted;

    let selected_y = (0..buf.area.height)
        .find(|&y| row_text(&buf, y).contains("> [cmd]"))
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
            line.contains("  [skill]") && !line.contains("> [skill]")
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
fn render_completion_popup_renders_top_divider_above_candidates() {
    for (preset, divider) in [("default", "────"), ("ascii", "----")] {
        let preset_table = load_builtin_tui_preset(preset).expect("built-in preset");
        let cfg = resolve_tui_config(None, Some(&preset_table), &toml::Table::new())
            .expect("resolve built-in preset");
        let mut app = test_app().with_tui_config(cfg);
        type_text(&mut app, "/he");

        let buf = render_buffer(&app, 90, 24);
        let item_y = (0..buf.area.height)
            .find(|&y| row_text(&buf, y).contains("> /help"))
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

    let initial = render_to_string(&app, 90, 16);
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
    let after_one_page = render_to_string(&app, 90, 16);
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
        rendered.contains(r#"{"command":"echo visible-after-html"}"#),
        "HTML-like hook reason must not hide serialized arguments:\n{rendered}"
    );
}

#[test]
fn searchable_overlays_place_cursor_on_search_bar_for_select_and_palette() {
    // Overlay::Select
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

    // Overlay::Palette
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
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "cargo test" }),
        None,
        reply_tx,
    ));

    let guarded_buf = render_buffer(&app, 90, 16);
    let guarded_screen = render_to_string(&app, 90, 16);
    assert!(
        guarded_screen.contains("Permission Required (keys guarded)"),
        "expected guarded title hint:\n{guarded_screen}"
    );
    let allow_y = (0..guarded_buf.area.height)
        .find(|&y| row_text(&guarded_buf, y).contains("[y] Allow once"))
        .expect("allow button row");
    let allow_row = row_text(&guarded_buf, allow_y);
    let allow_x =
        u16::try_from(allow_row[..allow_row.find("[y] Allow once").expect("btn")].width())
            .expect("x fits u16");
    assert_eq!(
        guarded_buf[(allow_x, allow_y)].style().fg,
        app.theme().chrome.muted.fg,
        "guarded permission buttons should be dimmed with chrome.muted"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(allow_x, allow_y),
        Some(HitTarget::PermissionButton(PermissionChoice::AllowOnce)),
        "guarded permission button mouse hit target must stay registered"
    );

    let t_unlock = t_open + PERMISSION_GUARD_WINDOW;
    app.set_task_clock_override(Some(t_unlock));
    assert!(app.expire_permission_guard(t_unlock));

    let unlocked_buf = render_buffer(&app, 90, 16);
    let unlocked_screen = render_to_string(&app, 90, 16);
    assert!(
        unlocked_screen.contains("Permission Required (y/a/n/d, Esc cancel)"),
        "expected normal hotkey hint after guard expiry:\n{unlocked_screen}"
    );
    assert_eq!(
        unlocked_buf[(allow_x, allow_y)].style().fg,
        app.theme().overlay.selected.fg,
        "unlocked selected permission button should restore overlay.selected style"
    );
}

#[test]
fn exit_plan_mode_overlay_renders_keys_guarded_hint_and_restores_hotkeys_after_expiry() {
    let t0 = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(t0));
    _ = app.handle_key_at(key('t'), t0);

    let t_open = t0 + Duration::from_millis(100);
    app.set_task_clock_override(Some(t_open));
    let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        EXIT_PLAN_MODE_TOOL_NAME,
        json!({ "summary": "Ready to implement" }),
        None,
        reply_tx,
    ));

    let guarded_buf = render_buffer(&app, 90, 16);
    let guarded_screen = render_to_string(&app, 90, 16);

    assert!(
        guarded_screen.contains("Exit Plan Mode (keys guarded)"),
        "expected guarded Exit Plan Mode title hint:\n{guarded_screen}"
    );
    let button_y = (0..guarded_buf.area.height)
        .find(|&y| row_text(&guarded_buf, y).contains("[y] Exit Plan"))
        .expect("Exit Plan Mode button row");
    let button_row = row_text(&guarded_buf, button_y);
    let confirm_x =
        u16::try_from(button_row[..button_row.find("[y] Exit Plan").expect("confirm btn")].width())
            .expect("confirm x fits u16");
    let cancel_x = u16::try_from(
        button_row[..button_row.find("[n] Stay in Plan").expect("cancel btn")].width(),
    )
    .expect("cancel x fits u16");
    assert_eq!(
        guarded_buf[(confirm_x, button_y)].style().fg,
        app.theme().chrome.muted.fg,
        "guarded confirm button should be dimmed with chrome.muted"
    );
    assert_eq!(
        guarded_buf[(cancel_x, button_y)].style().fg,
        app.theme().chrome.muted.fg,
        "guarded cancel button should be dimmed with chrome.muted"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(confirm_x, button_y),
        Some(HitTarget::ConfirmButton(true)),
        "guarded Exit Plan Mode confirm button hit target must stay registered"
    );
    assert_eq!(
        app.hit_map().borrow().hit_test(cancel_x, button_y),
        Some(HitTarget::ConfirmButton(false)),
        "guarded Exit Plan Mode cancel button hit target must stay registered"
    );

    let t_unlock = t_open + PERMISSION_GUARD_WINDOW;
    app.set_task_clock_override(Some(t_unlock));
    assert!(app.expire_permission_guard(t_unlock));

    let unlocked_buf = render_buffer(&app, 90, 16);
    let unlocked_screen = render_to_string(&app, 90, 16);

    assert!(
        unlocked_screen.contains("Exit Plan Mode (y/n, Esc cancel)"),
        "expected normal Exit Plan Mode hotkey hint after guard expiry:\n{unlocked_screen}"
    );
    assert_eq!(
        unlocked_buf[(cancel_x, button_y)].style().fg,
        app.theme().overlay.selected.fg,
        "unlocked selected Exit Plan Mode button should restore overlay.selected style"
    );
    assert_eq!(
        unlocked_buf[(confirm_x, button_y)].style().fg,
        app.theme().overlay.item.fg,
        "unlocked unselected Exit Plan Mode button should restore overlay.item style"
    );
}
