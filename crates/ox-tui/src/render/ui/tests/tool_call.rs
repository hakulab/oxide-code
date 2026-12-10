use indoc::indoc;
use insta::assert_snapshot;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_core::tools::{DisplayBlock, DisplayField, ToolDisplay};
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;

use super::{
    ctrl, render_buffer, render_snapshot, render_snapshot_matrix, render_to_string, test_app,
};
use crate::app::App;
use crate::style::config::{
    Density, MessagePrefix, TuiConfigPatch, load_builtin_tui_preset, resolve_tui_config,
};
use crate::test_support::row_text;

const ALL_BLOCKS_DIFF: &str = indoc! {"
    --- a/src/lib.rs
    +++ b/src/lib.rs
    @@ -9,3 +9,3 @@
     fn add(a: i32) -> i32 {
    -    a + 1
    +    a + 2
     }"
};

#[test]
fn render_tool_display_all_blocks_collapsed_and_expanded() {
    let mut app = test_app();

    // Code block with lang, title, start_line, and truncation
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_code".into(),
        name: "inspect".into(),
        arguments: serde_json::json!({"path": "src/lib.rs"}),
        summary: Some("src/lib.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_code".into(),
        name: "inspect".into(),
        content: "fn add(a: i32) -> i32 { a + 1 }".into(),
        is_error: false,
        display: Some(ToolDisplay::default().with_preview("2 lines").with_block(
            DisplayBlock::Code {
                lang: Some("rs".into()),
                title: Some("snippet".into()),
                start_line: Some(9),
                content: "// compute\nfn add(a: i32) -> i32 { a + 1 }".into(),
                truncated: true,
                omitted_lines: None,
            },
        )),
    });

    // Diff block with path, +add / -del, hunks, header, +/-/context lines
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_diff".into(),
        name: "patch".into(),
        arguments: serde_json::json!({"path": "src/lib.rs"}),
        summary: Some("src/lib.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_diff".into(),
        name: "patch".into(),
        content: "patched".into(),
        is_error: false,
        display: Some(ToolDisplay::default().with_preview("+1 -1").with_block(
            DisplayBlock::Diff {
                path: Some("src/lib.rs".into()),
                lang: Some("rs".into()),
                additions: Some(1),
                deletions: Some(1),
                content: ALL_BLOCKS_DIFF.into(),
                truncated: false,
                omitted_lines: None,
            },
        )),
    });

    // Markdown + Fields + Text (normal + error) in a single multi-block tool result
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_multi".into(),
        name: "analyze".into(),
        arguments: serde_json::json!({"target": "workspace"}),
        summary: Some("workspace".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_multi".into(),
        name: "analyze".into(),
        content: "analysis complete".into(),
        is_error: false,
        display: Some(
            ToolDisplay::default()
                .with_preview("3 blocks")
                .with_block(DisplayBlock::Markdown {
                    title: Some("notes".into()),
                    content: "- Checked `ox-tui` rendering\n- **All good**".into(),
                    truncated: false,
                    omitted_lines: None,
                })
                .with_block(DisplayBlock::Fields {
                    title: Some("summary".into()),
                    fields: vec![
                        DisplayField {
                            key: "files".into(),
                            value: "12".into(),
                        },
                        DisplayField {
                            key: "duration".into(),
                            value: "140ms".into(),
                        },
                    ],
                })
                .with_block(DisplayBlock::Text {
                    title: Some("stderr".into()),
                    content: "warning: unused cache".into(),
                    is_error: true,
                    truncated: true,
                    omitted_lines: None,
                }),
        ),
    });

    finish_turn(&mut app);

    let collapsed = render_snapshot(&app, 84, 14);
    app.handle_key(ctrl('o'));
    let expanded = render_snapshot(&app, 84, 38);

    assert_snapshot!(render_snapshot_matrix([
        ("collapsed", collapsed),
        ("expanded", expanded),
    ]));
}

#[test]
fn render_tool_structured_fallback_collapsed_and_expanded() {
    let mut app = test_app();

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "f1".into(),
        name: "query".into(),
        arguments: serde_json::json!({
            "query": "tool display",
            "limit": 5,
            "tags": ["tui", "core"],
        }),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "f1".into(),
        name: "query".into(),
        content: "row 1\nrow 2".into(),
        is_error: false,
        display: None,
    });

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "f2".into(),
        name: "exec".into(),
        arguments: serde_json::json!(["cargo", "check"]),
        summary: None,
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "f2".into(),
        name: "exec".into(),
        content: "exit status 101".into(),
        is_error: true,
        display: None,
    });

    finish_turn(&mut app);

    let collapsed = render_snapshot(&app, 80, 12);
    app.handle_key(ctrl('o'));
    let expanded = render_snapshot(&app, 80, 22);

    assert_snapshot!(render_snapshot_matrix([
        ("collapsed", collapsed),
        ("expanded", expanded),
    ]));
}

#[test]
fn render_tool_display_narrow_and_tiny_widths() {
    let mut app = test_app();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "n1".into(),
        name: "patch".into(),
        arguments: serde_json::json!({"path": "crates/ox-tui/src/render/ui/tool_call.rs"}),
        summary: Some("crates/ox-tui/src/render/ui/tool_call.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "n1".into(),
        name: "patch".into(),
        content: "ok".into(),
        is_error: false,
        display: Some(
            ToolDisplay::default()
                .with_preview("+4 -2")
                .with_block(DisplayBlock::Diff {
                    path: Some("crates/ox-tui/src/render/ui/tool_call.rs".into()),
                    lang: Some("rs".into()),
                    additions: Some(4),
                    deletions: Some(2),
                    content: indoc! {"
                        @@ -1,2 +1,2 @@
                        -old line that wraps cleanly inside gutter
                        +new line that wraps cleanly inside gutter"
                    }
                    .into(),
                    truncated: true,
                    omitted_lines: None,
                }),
        ),
    });
    finish_turn(&mut app);

    let narrow_collapsed = render_snapshot(&app, 36, 10);
    app.handle_key(ctrl('o'));
    let narrow_expanded = render_snapshot(&app, 36, 18);

    // Ensure tiny widths never panic.
    _ = render_to_string(&app, 12, 10);
    _ = render_to_string(&app, 4, 8);

    assert_snapshot!(render_snapshot_matrix([
        ("narrow_collapsed_36", narrow_collapsed),
        ("narrow_expanded_36", narrow_expanded),
    ]));
}

#[test]
fn render_tool_display_ascii_mode_emits_pure_ascii() {
    let preset = load_builtin_tui_preset("ascii").expect("ascii preset exists");
    let config = resolve_tui_config(None, Some(&preset), &TuiConfigPatch::default());
    let mut app = test_app().with_tui_config(config);

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "a1".into(),
        name: "inspect".into(),
        arguments: serde_json::json!({"path": "crates/ox-tui/src/render/ui/tool_call.rs"}),
        summary: Some("crates/ox-tui/src/render/ui/tool_call.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "a1".into(),
        name: "inspect".into(),
        content: "done".into(),
        is_error: false,
        display: Some(
            ToolDisplay::default()
                .with_preview("10 lines")
                .with_block(DisplayBlock::Code {
                    lang: Some("rs".into()),
                    title: Some("snippet".into()),
                    start_line: Some(1),
                    content: "let x = 1;".into(),
                    truncated: true,
                    omitted_lines: None,
                })
                .with_block(DisplayBlock::Markdown {
                    title: Some("notes".into()),
                    content: "- item one\n---".into(),
                    truncated: false,
                    omitted_lines: None,
                }),
        ),
    });
    finish_turn(&mut app);

    let collapsed = render_to_string(&app, 64, 12);
    assert!(
        collapsed.is_ascii(),
        "collapsed ASCII output contained non-ASCII:\n{collapsed}"
    );

    app.handle_key(ctrl('o'));
    let expanded = render_to_string(&app, 64, 20);
    assert!(
        expanded.is_ascii(),
        "expanded ASCII output contained non-ASCII:\n{expanded}"
    );
    assert!(expanded.contains("   | "));
    assert!(expanded.contains("... (truncated)"));
}

#[test]
fn render_expanded_tool_call_rail_aligns_with_status_icon_across_styles_and_densities() {
    for preset_name in ["default", "nerd", "ascii"] {
        for density in [Density::Normal, Density::Compact] {
            for (style_name, user_prefix) in [
                ("rail", MessagePrefix::rail("▎ ")),
                ("prompt", MessagePrefix::simple("❯ ")),
            ] {
                let preset = load_builtin_tui_preset(preset_name).expect("preset exists");
                let mut config =
                    resolve_tui_config(None, Some(&preset), &TuiConfigPatch::default());
                config.chrome.density = density;
                config.chrome.prefixes.user = user_prefix;
                let icon = config.glyphs.tool_ok.clone();
                let rail = if config.glyphs.is_ascii() { "|" } else { "│" };
                let expected_col =
                    unicode_width::UnicodeWidthStr::width(config.glyphs.tool_expanded.as_str()) + 2;

                let mut app = test_app().with_tui_config(config);
                app.handle_key(ctrl('o'));
                app.apply_agent_event(AgentEvent::ToolCallStart {
                    id: "align_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "Cargo.toml"}),
                    summary: Some("Cargo.toml".into()),
                });
                app.apply_agent_event(AgentEvent::ToolResult {
                    call_id: "align_1".into(),
                    name: "read".into(),
                    content: "line one\nline two".into(),
                    is_error: false,
                    display: None,
                });
                finish_turn(&mut app);

                let buf = render_buffer(&app, 70, 14);
                let area = buf.area();
                let rows: Vec<String> = (area.top()..area.bottom())
                    .map(|y| row_text(&buf, y))
                    .collect();

                let header_row =
                    rows.iter()
                        .find(|row| row.contains("read"))
                        .unwrap_or_else(|| {
                            panic!("missing tool header for {preset_name}/{density:?}/{style_name}")
                        });
                let icon_byte = header_row
                    .find(&icon)
                    .unwrap_or_else(|| panic!("missing status icon {icon:?} in {header_row:?}"));
                let icon_col = unicode_width::UnicodeWidthStr::width(&header_row[..icon_byte]);
                assert_eq!(icon_col, expected_col);

                let body_rows: Vec<&String> = rows
                    .iter()
                    .filter(|row| {
                        row.contains("path:") || row.contains("out:") || row.contains("line two")
                    })
                    .collect();
                assert_eq!(body_rows.len(), 3);
                for body_row in body_rows {
                    let rail_byte = body_row
                        .find(rail)
                        .unwrap_or_else(|| panic!("missing gutter rail {rail:?} in {body_row:?}"));
                    let rail_col = unicode_width::UnicodeWidthStr::width(&body_row[..rail_byte]);
                    assert_eq!(
                        rail_col, icon_col,
                        "preset={preset_name} density={density:?} style={style_name}: header={header_row:?} body={body_row:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn render_tool_display_applies_semantic_cell_colors() {
    let mut app = test_app();
    app.handle_key(ctrl('o'));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "s1".into(),
        name: "patch".into(),
        arguments: serde_json::json!({"path": "src/main.rs"}),
        summary: Some("src/main.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "s1".into(),
        name: "patch".into(),
        content: "ok".into(),
        is_error: false,
        display: Some(
            ToolDisplay::default()
                .with_block(DisplayBlock::Diff {
                    path: Some("src/main.rs".into()),
                    lang: Some("rs".into()),
                    additions: Some(3),
                    deletions: Some(1),
                    content: indoc! {"
                        --- a/src/main.rs
                        +++ b/src/main.rs
                        @@ -1,3 +1,3 @@
                         context_line
                        -removed_line
                        +added_line"
                    }
                    .into(),
                    truncated: false,
                    omitted_lines: None,
                })
                .with_block(DisplayBlock::Code {
                    lang: Some("rs".into()),
                    title: None,
                    start_line: Some(1),
                    content: "fn main() { let s = \"hi\"; }".into(),
                    truncated: false,
                    omitted_lines: None,
                })
                .with_block(DisplayBlock::Text {
                    title: Some("stderr_note".into()),
                    content: "fatal_detail".into(),
                    is_error: true,
                    truncated: false,
                    omitted_lines: None,
                }),
        ),
    });
    finish_turn(&mut app);

    let buf = render_buffer(&app, 80, 30);
    let theme = app.theme();

    // Header: fold marker muted, tool status ok with bold name, colored diff stats.
    assert_eq!(find_cell_fg(&buf, "▾"), theme.chrome.muted.fg);
    assert_eq!(find_cell_fg(&buf, "patch"), theme.tool.ok.fg);
    assert!(
        find_cell_modifier(&buf, "patch").is_some_and(|m| m.contains(Modifier::BOLD)),
        "tool name should be bold"
    );
    assert_eq!(find_cell_fg(&buf, "+3"), theme.diff.added.fg);
    assert_eq!(find_cell_fg(&buf, "-1"), theme.diff.removed.fg);

    // Gutter rail uses chrome.border on ok.
    assert_eq!(find_cell_fg(&buf, "│"), theme.chrome.border.fg);

    // Diff semantic colors with subtle background tints on truecolor themes.
    assert_eq!(find_cell_bg(&buf, "removed_line"), theme.diff.removed.bg);
    assert_eq!(find_cell_bg(&buf, "added_line"), theme.diff.added.bg);

    // Code block syntax highlighting.
    assert_eq!(find_cell_fg(&buf, "fn "), theme.code.keyword.fg);
    assert_eq!(find_cell_fg(&buf, "\"hi\""), theme.code.string.fg);

    // Error text block title + body.
    assert_eq!(find_cell_fg(&buf, "stderr_note"), theme.tool.error.fg);
    assert_eq!(find_cell_fg(&buf, "fatal_detail"), theme.tool.error.fg);
}

#[test]
fn render_shell_entry_supports_collapsed_preview_and_expanded_output() {
    let mut app = test_app();
    app.record_shell_result(
        "seq 5".into(),
        "line 1\nline 2\nline 3\nline 4\nline 5".into(),
        Some(0),
        true,
    );
    app.record_shell_result("false".into(), "boom".into(), Some(1), false);

    let collapsed = render_to_string(&app, 70, 14);
    assert!(collapsed.contains("▸  ✓ !seq 5  exit 0"));
    assert!(collapsed.contains("   │ line 1"));
    assert!(collapsed.contains("   │ line 3"));
    assert!(!collapsed.contains("   │ line 4"));
    assert!(collapsed.contains("   │ \u{2026} +2 more lines"));
    assert!(collapsed.contains("▸  ✗ !false  [local]  exit 1"));
    assert!(collapsed.contains("   │ boom"));

    app.handle_key(ctrl('o'));
    let expanded = render_to_string(&app, 70, 16);
    assert!(expanded.contains("▾  ✓ !seq 5  exit 0"));
    assert!(expanded.contains("   │ line 4"));
    assert!(expanded.contains("   │ line 5"));
    assert!(!expanded.contains("+2 more lines"));
}

fn finish_turn(app: &mut App) {
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
}

fn find_cell_fg(buf: &Buffer, needle: &str) -> Option<ratatui::style::Color> {
    find_cell(buf, needle).map(|cell| cell.fg)
}

fn find_cell_bg(buf: &Buffer, needle: &str) -> Option<ratatui::style::Color> {
    find_cell(buf, needle).map(|cell| cell.bg)
}

fn find_cell_modifier(buf: &Buffer, needle: &str) -> Option<Modifier> {
    find_cell(buf, needle).map(|cell| cell.modifier)
}

fn find_cell<'a>(buf: &'a Buffer, needle: &str) -> Option<&'a ratatui::buffer::Cell> {
    let area = buf.area();
    for y in area.top()..area.bottom() {
        let row = row_text(buf, y);
        if let Some(byte_idx) = row.find(needle) {
            let col = unicode_width::UnicodeWidthStr::width(&row[..byte_idx]);
            if let Ok(col_u16) = u16::try_from(col)
                && col_u16 < area.width
            {
                return Some(&buf[(area.x + col_u16, y)]);
            }
        }
    }
    None
}
