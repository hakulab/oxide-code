use indoc::indoc;
use rmcp::model::CallToolResult;
use serde_json::json;

use super::super::*;
use crate::protocol::{DisplayBlock, MAX_DISPLAY_LINES, ToolDisplay};

#[test]
fn convert_call_tool_result_flattens_content_blocks() {
    let parsed: CallToolResult = serde_json::from_value(json!({
        "content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "mimeType": "image/png", "data": "abc"},
            {"type": "audio", "mimeType": "audio/wav", "data": "xyz"},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
            {"type": "resource", "resource": {"uri": "file:///bin.dat", "blob": "AAAA"}},
            {"type": "resource_link", "uri": "file:///link.txt", "name": "link.txt"}
        ],
        "isError": true
    }))
    .expect("parse result");
    let mapped = convert_call_tool_result(parsed);
    let expected = indoc! {"
        hello
        [image: image/png]
        [audio: audio/wav]
        body
        [resource: file:///bin.dat]
        [resource: file:///link.txt]"
    };
    assert_eq!(mapped.content, expected);
    assert!(mapped.is_error);
    assert_eq!(
        mapped.display,
        serde_json::to_value(ToolDisplay {
            summary: None,
            preview: None,
            blocks: vec![DisplayBlock::Text {
                title: None,
                content: expected.into(),
                is_error: true,
                truncated: false,
                omitted_lines: None,
            }],
        })
        .ok()
    );
}

#[test]
fn convert_call_tool_result_uses_structured_content_as_fallback() {
    let detail = json!({"status": "failed", "count": 3});
    let structured_only: CallToolResult = serde_json::from_value(json!({
        "content": [],
        "structuredContent": detail,
        "isError": true
    }))
    .expect("parse structured-only result");
    let with_text: CallToolResult = serde_json::from_value(json!({
        "content": [{"type": "text", "text": "summary"}],
        "structuredContent": {"status": "ok"}
    }))
    .expect("parse result with both content and structuredContent");

    let mapped = convert_call_tool_result(structured_only);
    let mapped_with_text = convert_call_tool_result(with_text);

    assert_eq!(
        serde_json::from_str::<Value>(&mapped.content).unwrap(),
        detail
    );
    assert!(mapped.is_error);
    assert_eq!(mapped_with_text.content, "summary");
}

#[test]
fn build_mcp_display_selects_code_text_or_none() {
    let cases = [
        (
            "valid_json",
            r#"{"a":1,"b":[2,3]}"#,
            false,
            Some(ToolDisplay {
                summary: None,
                preview: Some("7 lines".into()),
                blocks: vec![DisplayBlock::Code {
                    lang: Some("json".into()),
                    title: None,
                    start_line: None,
                    content: indoc! {r#"
                        {
                          "a": 1,
                          "b": [
                            2,
                            3
                          ]
                        }"#
                    }
                    .into(),
                    truncated: false,
                    omitted_lines: None,
                }],
            }),
        ),
        (
            "plain_text",
            "pong",
            false,
            Some(ToolDisplay {
                summary: None,
                preview: Some("1 line".into()),
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: "pong".into(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }],
            }),
        ),
        (
            "invalid_json_falls_back_to_text",
            "{not valid json",
            false,
            Some(ToolDisplay {
                summary: None,
                preview: Some("1 line".into()),
                blocks: vec![DisplayBlock::Text {
                    title: None,
                    content: "{not valid json".into(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }],
            }),
        ),
        ("empty_returns_none", "", false, None),
    ];

    for (name, content, is_error, expected) in cases {
        assert_eq!(
            build_mcp_display(content, is_error),
            expected,
            "case `{name}`"
        );
    }
}

#[test]
fn build_mcp_display_truncates_over_max_display_lines() {
    let long_text = (0..MAX_DISPLAY_LINES + 15)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let display = build_mcp_display(&long_text, false).expect("truncated display");

    assert_eq!(
        display.preview.as_deref(),
        Some(format!("{} lines", MAX_DISPLAY_LINES + 15).as_str())
    );
    match display.blocks.as_slice() {
        [
            DisplayBlock::Text {
                content,
                is_error,
                truncated,
                omitted_lines,
                ..
            },
        ] => {
            assert_eq!(content.lines().count(), MAX_DISPLAY_LINES);
            assert!(!is_error);
            assert!(*truncated);
            assert_eq!(*omitted_lines, Some(15));
        }
        other => panic!("expected truncated Text block, got {other:?}"),
    }
}
