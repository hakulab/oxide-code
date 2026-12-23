use indoc::indoc;
use insta::assert_snapshot;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::StopReason;
use ox_protocol::display::{DisplayBlock, DisplayField, ToolDisplay};
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;

use super::{
    ctrl, render_buffer, render_snapshot, render_snapshot_matrix, render_to_string, test_app,
};
use crate::app::App;
use crate::style::config::{load_builtin_tui_preset, resolve_tui_config};
use crate::test_support::row_text;

const ALL_BLOCKS_DIFF: &str = indoc! {"
    --- a/src/lib.rs
    +++ b/src/lib.rs
    @@ -9,3 +9,3 @@
     fn add(a: i32) -> i32 {
    -    a + 1
    +    a + 2
     }
"};

fn diff_block(
    path: &str,
    lang: &str,
    start_line: Option<usize>,
    additions: usize,
    deletions: usize,
    content: impl Into<String>,
    truncated: bool,
) -> DisplayBlock {
    DisplayBlock::Diff {
        path: Some(path.into()),
        lang: Some(lang.into()),
        start_line,
        additions: Some(additions),
        deletions: Some(deletions),
        old_text: None,
        new_text: None,
        content: content.into(),
        truncated,
        omitted_lines: None,
    }
}

#[test]
fn render_tool_display_all_blocks_collapsed_and_expanded() {
    let mut app = test_app();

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
        display: serde_json::to_value(ToolDisplay::default().with_preview("2 lines").with_block(
            DisplayBlock::Code {
                lang: Some("rs".into()),
                title: Some("snippet".into()),
                start_line: Some(9),
                content: "// compute\nfn add(a: i32) -> i32 { a + 1 }".into(),
                truncated: true,
                omitted_lines: None,
            },
        ))
        .ok(),
    });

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
        display: serde_json::to_value(ToolDisplay::default().with_preview("+1 -1").with_block(
            diff_block("src/lib.rs", "rs", None, 1, 1, ALL_BLOCKS_DIFF, false),
        ))
        .ok(),
    });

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
        display: serde_json::to_value(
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
        )
        .ok(),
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
        display: serde_json::to_value(
            ToolDisplay::default()
                .with_preview("+4 -2")
                .with_block(DisplayBlock::Diff {
                    path: Some("crates/ox-tui/src/render/ui/tool_call.rs".into()),
                    lang: Some("rs".into()),
                    start_line: Some(1),
                    additions: Some(4),
                    deletions: Some(2),
                    old_text: None,
                    new_text: None,
                    content: indoc! {"
                        @@ -1,2 +1,2 @@
                        -old line that wraps cleanly inside gutter
                        +new line that wraps cleanly inside gutter
                    "}
                    .into(),
                    truncated: true,
                    omitted_lines: None,
                }),
        )
        .ok(),
    });
    finish_turn(&mut app);

    let narrow_collapsed = render_snapshot(&app, 36, 10);
    app.handle_key(ctrl('o'));
    let narrow_expanded = render_snapshot(&app, 36, 18);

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
    let config =
        resolve_tui_config(None, Some(&preset), &toml::Table::new()).expect("resolve ascii");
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
        display: serde_json::to_value(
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
        )
        .ok(),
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
        display: serde_json::to_value(
            ToolDisplay::default()
                .with_block(DisplayBlock::Diff {
                    path: Some("src/main.rs".into()),
                    lang: Some("rs".into()),
                    start_line: Some(1),
                    additions: Some(3),
                    deletions: Some(1),
                    old_text: None,
                    new_text: None,
                    content: indoc! {"
                        --- a/src/main.rs
                        +++ b/src/main.rs
                        @@ -1,3 +1,3 @@
                         context_line
                        -removed_line
                        +added_line
                    "}
                    .into(),
                    truncated: false,
                    omitted_lines: None,
                })
                .with_block(DisplayBlock::Code {
                    lang: Some("rs".into()),
                    title: None,
                    start_line: Some(1),
                    content: r#"fn main() { let s = "hi"; }"#.into(),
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
        )
        .ok(),
    });
    finish_turn(&mut app);

    let buf = render_buffer(&app, 80, 30);
    let theme = app.theme();

    assert_eq!(find_cell_fg(&buf, "▾"), theme.chrome.muted.fg);
    assert_eq!(find_cell_fg(&buf, "patch"), theme.tool.ok.fg);
    assert!(
        find_cell_modifier(&buf, "patch").is_some_and(|m| m.contains(Modifier::BOLD)),
        "tool name should be bold"
    );
    assert_eq!(find_cell_fg(&buf, "+3"), theme.diff.added.fg);
    assert_eq!(find_cell_fg(&buf, "-1"), theme.diff.removed.fg);

    assert_eq!(find_cell_fg(&buf, "│"), theme.chrome.border.fg);

    assert_eq!(find_cell_bg(&buf, "removed_line"), theme.diff.removed.bg);
    assert_eq!(find_cell_bg(&buf, "added_line"), theme.diff.added.bg);

    assert_eq!(find_cell_fg(&buf, "fn "), theme.code.keyword.fg);
    assert_eq!(find_cell_fg(&buf, r#""hi""#), theme.code.string.fg);

    assert_eq!(find_cell_fg(&buf, "stderr_note"), theme.tool.error.fg);
    assert_eq!(find_cell_fg(&buf, "fatal_detail"), theme.tool.error.fg);
}

#[test]
fn render_shell_entry_supports_collapsed_preview_and_expanded_output() {
    let mut app = test_app();
    app.record_shell_result(
        "seq 5".into(),
        indoc! {"
            line 1
            line 2
            line 3
            line 4
            line 5
        "}
        .into(),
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

#[test]
fn render_running_tool_call_live_progress_updates_and_clears_on_result() {
    let mut app = test_app();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "sub_1".into(),
        name: "invoke_subagent".into(),
        arguments: serde_json::json!({"prompt": "audit crate"}),
        summary: Some("audit crate".into()),
    });
    app.apply_agent_event(AgentEvent::ToolProgress {
        call_id: "sub_1".into(),
        name: "invoke_subagent".into(),
        detail: concat!("\x1b[31m", "turn 1\n·\tread\x1b[0m").into(),
    });

    let running = render_to_string(&app, 90, 12);
    let collapsed_rows: Vec<&str> = running
        .lines()
        .filter(|line| line.starts_with('▸'))
        .collect();
    assert_eq!(
        collapsed_rows.len(),
        1,
        "running tool call must render on a single collapsed row:\n{running}"
    );
    let tool_row = collapsed_rows[0];
    assert!(
        tool_row.contains("invoke_subagent audit crate") && tool_row.contains("turn 1 · read"),
        "expected sanitized live progress badge on collapsed tool row, got: {tool_row:?}"
    );
    assert!(
        !running.contains('│'),
        "collapsed running tool call must not render body lines:\n{running}"
    );
    assert!(
        !running.contains('\x1b') && !tool_row.contains("[31m") && !tool_row.contains("[0m"),
        "rendered frame must contain no ANSI remnants, got: {tool_row:?}"
    );

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "sub_1".into(),
        name: "invoke_subagent".into(),
        content: "all checks passed".into(),
        is_error: false,
        display: None,
    });
    finish_turn(&mut app);

    let finished = render_to_string(&app, 90, 12);
    assert!(
        finished.contains("▸  ✓ invoke_subagent audit crate"),
        "expected completed tool row after ToolResult:\n{finished}"
    );
    assert!(
        !finished.contains("turn 1 · read"),
        "live progress badge must disappear after ToolResult:\n{finished}"
    );
}

#[test]
fn tier1_inline_disclosure_preserves_20_line_boundary_and_bounds_raw_and_shell() {
    let lines_20: String = (1..=20)
        .map(|i| format!("exact-row-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut app_20 = test_app();
    app_20.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c20".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "short.txt"}),
        summary: Some("short.txt".into()),
    });
    app_20.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c20".into(),
        name: "read".into(),
        content: lines_20,
        is_error: false,
        display: None,
    });
    app_20.set_expanded(true);
    let rendered_20 = render_to_string(&app_20, 80, 30);
    assert!(rendered_20.contains("exact-row-1"));
    assert!(rendered_20.contains("exact-row-20"));
    assert!(
        !rendered_20.contains("[Show all"),
        "20-line body must render verbatim:\n{rendered_20}"
    );

    let lines_25: String = (1..=25)
        .map(|i| format!("raw-row-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");

    for ascii in [false, true] {
        let ellipsis = if ascii { "..." } else { "…" };
        let mut app = test_app();
        if ascii {
            let preset = load_builtin_tui_preset("ascii").expect("ascii preset");
            app = app.with_tui_config(
                resolve_tui_config(Some(&preset), None, &toml::Table::new()).expect("ascii cfg"),
            );
        }
        app.set_expanded(true);
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c_raw".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "big.txt"}),
            summary: Some("big.txt".into()),
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c_raw".into(),
            name: "read".into(),
            content: lines_25.clone(),
            is_error: false,
            display: None,
        });
        let raw_view = render_to_string(&app, 80, 28);
        assert!(raw_view.contains("raw-row-01") && raw_view.contains("raw-row-08"));
        assert!(!raw_view.contains("raw-row-09") && !raw_view.contains("raw-row-19"));
        assert!(raw_view.contains("raw-row-20") && raw_view.contains("raw-row-25"));
        assert!(raw_view.contains(&format!("{ellipsis} 11 lines omitted")));
        assert!(raw_view.contains("[Show all 25 lines]"));

        let mut shell_app = test_app();
        if ascii {
            let preset = load_builtin_tui_preset("ascii").expect("ascii preset");
            shell_app = shell_app.with_tui_config(
                resolve_tui_config(Some(&preset), None, &toml::Table::new()).expect("cfg"),
            );
        }
        shell_app.set_expanded(true);
        shell_app.record_shell_result("seq 25".into(), lines_25.clone(), Some(0), true);
        let shell_view = render_to_string(&shell_app, 80, 28);
        assert!(shell_view.contains("raw-row-01") && shell_view.contains("raw-row-08"));
        assert!(!shell_view.contains("raw-row-15"));
        assert!(shell_view.contains("raw-row-20") && shell_view.contains("raw-row-25"));
        assert!(shell_view.contains(&format!("{ellipsis} 11 lines omitted")));
        assert!(shell_view.contains("[Show all 25 lines]"));
    }
}

#[test]
fn tier1_inline_disclosure_bounds_json_code_and_diff_blocks() {
    let json_25 = serde_json::to_string(
        &(1..=25)
            .map(|i| format!("json-item-{i:02}"))
            .collect::<Vec<_>>(),
    )
    .expect("json array");
    let mut json_app = test_app();
    json_app.set_expanded(true);
    json_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_json".into(),
        name: "api".into(),
        arguments: serde_json::json!({}),
        summary: Some("payload".into()),
    });
    json_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_json".into(),
        name: "api".into(),
        content: json_25,
        is_error: false,
        display: None,
    });
    let json_view = render_to_string(&json_app, 80, 28);
    assert!(json_view.contains("json-item-01") && json_view.contains("json-item-25"));
    assert!(!json_view.contains("json-item-12"));
    assert!(json_view.contains("[Show all 27 lines]"));

    let code_25: String = (1..=25)
        .map(|i| format!("let v{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut code_app = test_app();
    code_app.set_expanded(true);
    code_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_code".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        summary: Some("src/lib.rs".into()),
    });
    code_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_code".into(),
        name: "read".into(),
        content: code_25.clone(),
        is_error: false,
        display: serde_json::to_value(ToolDisplay::default().with_block(DisplayBlock::Code {
            lang: Some("rs".into()),
            title: None,
            start_line: Some(10),
            content: code_25,
            truncated: false,
            omitted_lines: None,
        }))
        .ok(),
    });
    let code_view = render_to_string(&code_app, 80, 28);
    assert!(code_view.contains("10 │ let v1 = 1;") && code_view.contains("17 │ let v8 = 8;"));
    assert!(!code_view.contains("let v15 = 15;"));
    assert!(code_view.contains("29 │ let v20 = 20;") && code_view.contains("34 │ let v25 = 25;"));
    assert!(code_view.contains("… 11 lines omitted") && code_view.contains("[Show all 25 lines]"));

    let diff_25 = format!(
        "@@ -1,25 +1,25 @@\n{}",
        (1..=25)
            .map(|i| format!("+diff-line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let mut diff_app = test_app();
    diff_app.set_expanded(true);
    diff_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_diff".into(),
        name: "patch".into(),
        arguments: serde_json::json!({}),
        summary: Some("src/lib.rs".into()),
    });
    diff_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_diff".into(),
        name: "patch".into(),
        content: "ok".into(),
        is_error: false,
        display: serde_json::to_value(ToolDisplay::default().with_block(diff_block(
            "src/lib.rs",
            "rs",
            None,
            25,
            0,
            diff_25,
            false,
        )))
        .ok(),
    });
    let diff_view = render_to_string(&diff_app, 80, 28);
    assert!(diff_view.contains("diff-line-01") && diff_view.contains("diff-line-08"));
    assert!(!diff_view.contains("diff-line-12"));
    assert!(diff_view.contains("diff-line-20") && diff_view.contains("diff-line-25"));
    assert!(diff_view.contains("[Show all 25 lines]"));
}

#[test]
fn tier1_inline_disclosure_bounds_multi_hunk_diff_blocks() {
    let multi_hunk_diff = indoc! {"
        @@ -1,4 +1,9 @@
        +hunk1-a1
        +hunk1-a2
        +hunk1-a3
        +hunk1-a4
        +hunk1-a5
        +hunk1-a6
        +hunk1-a7
        +hunk1-a8
        +hunk1-a9
        @@ -20,2 +25,9 @@
        +hunk2-b1
        +hunk2-b2
        +hunk2-b3
        +hunk2-b4
        +hunk2-b5
        +hunk2-b6
        +hunk2-b7
        +hunk2-b8
        +hunk2-b9
        @@ -40,2 +50,8 @@
        +hunk3-c1
        +hunk3-c2
        +hunk3-c3
        +hunk3-c4
        +hunk3-c5
        +hunk3-c6
        +hunk3-c7
        +hunk3-c8
    "};
    let mut multi_diff_app = test_app();
    multi_diff_app.set_expanded(true);
    multi_diff_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_mh".into(),
        name: "patch".into(),
        arguments: serde_json::json!({}),
        summary: Some("src/multi.rs".into()),
    });
    multi_diff_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_mh".into(),
        name: "patch".into(),
        content: "ok".into(),
        is_error: false,
        display: serde_json::to_value(ToolDisplay::default().with_block(diff_block(
            "src/multi.rs",
            "rs",
            None,
            26,
            0,
            multi_hunk_diff.to_owned(),
            false,
        )))
        .ok(),
    });
    let mh_view = render_to_string(&multi_diff_app, 80, 28);
    assert!(mh_view.contains("hunk1-a1") && mh_view.contains("hunk1-a8"));
    assert!(!mh_view.contains("hunk2-b5"));
    assert!(mh_view.contains("hunk3-c3") && mh_view.contains("hunk3-c8"));
    assert!(mh_view.contains("[Show all 26 lines]"));
}

#[test]
fn tier1_inline_disclosure_bounds_fields_and_text_blocks_folding_omitted_lines() {
    let fields_24: Vec<DisplayField> = (1..=24)
        .map(|i| DisplayField {
            key: format!("field_{i:02}"),
            value: format!("val_{i:02}"),
        })
        .collect();
    let mut fields_app = test_app();
    fields_app.set_expanded(true);
    fields_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_fields".into(),
        name: "inspect".into(),
        arguments: serde_json::json!({}),
        summary: Some("meta".into()),
    });
    fields_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_fields".into(),
        name: "inspect".into(),
        content: "ok".into(),
        is_error: false,
        display: serde_json::to_value(ToolDisplay::default().with_block(DisplayBlock::Fields {
            title: None,
            fields: fields_24,
        }))
        .ok(),
    });
    let fields_view = render_to_string(&fields_app, 80, 28);
    assert!(fields_view.contains("field_01") && fields_view.contains("field_08"));
    assert!(!fields_view.contains("field_12"));
    assert!(fields_view.contains("field_19") && fields_view.contains("field_24"));
    assert!(fields_view.contains("[Show all 24 lines]"));

    let text_25: String = (1..=25)
        .map(|i| format!("text-block-row-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut text_app = test_app();
    text_app.set_expanded(true);
    text_app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c_text".into(),
        name: "log".into(),
        arguments: serde_json::json!({}),
        summary: Some("out.log".into()),
    });
    text_app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c_text".into(),
        name: "log".into(),
        content: "ok".into(),
        is_error: false,
        display: serde_json::to_value(ToolDisplay::default().with_block(DisplayBlock::Text {
            title: None,
            content: text_25,
            is_error: false,
            truncated: true,
            omitted_lines: Some(10),
        }))
        .ok(),
    });
    let text_view = render_to_string(&text_app, 80, 28);
    assert!(text_view.contains("text-block-row-01") && text_view.contains("text-block-row-08"));
    assert!(!text_view.contains("text-block-row-12"));
    assert!(text_view.contains("text-block-row-20") && text_view.contains("text-block-row-25"));
    assert!(
        text_view.contains("21 lines omitted") && text_view.contains("[Show all 35 lines]"),
        "upstream omitted_lines must fold into inline disclosure counts:\n{text_view}"
    );
}

#[test]
fn tier1_inline_disclosure_bounds_single_wrapped_line_and_narrow_widths() {
    let mut long_line_app = test_app();
    long_line_app.set_expanded(true);
    let long_single_line = (1..=80)
        .map(|i| format!("token{i:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    long_line_app.record_shell_result("echo long".into(), long_single_line, Some(0), true);
    let wrapped_view = render_to_string(&long_line_app, 28, 28);
    assert!(
        wrapped_view.contains("lines omitted") && wrapped_view.contains("[Show all"),
        "single long wrapped line must trigger Stage 2 disclosure:\n{wrapped_view}"
    );
    for width in 0..=16_u16 {
        _ = render_buffer(&long_line_app, width, 24);
    }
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
