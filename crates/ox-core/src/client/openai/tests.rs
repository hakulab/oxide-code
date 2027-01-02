use std::collections::BTreeMap;

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::client::Wire as _;
use crate::config::{ProviderConfig, ProviderWire};
use crate::test_support::{StubTool, TEST_MODEL, test_provider_config};
use crate::tools::Tool as _;

fn test_config(base_url: String) -> ProviderConfig {
    ProviderConfig {
        base_url: Some(base_url),
        api_key: Some("test-openai-key".into()),
        no_proxy: true,
        ..test_provider_config(ProviderWire::OpenAi)
    }
}

#[tokio::test]
async fn streams_reasoning_text_tool_call_and_usage() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        event: response.reasoning_summary_text.delta
        data: {"type":"response.reasoning_summary_text.delta","delta":"Thinking..."}

        event: response.output_item.done
        data: {"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":"enc-blob-123"}}

        event: response.output_text.delta
        data: {"type":"response.output_text.delta","delta":"Hello "}

        event: response.output_text.delta
        data: {"type":"response.output_text.delta","delta":"world!"}

        event: response.output_item.done
        data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_42","name":"read_file","arguments":"{\"path\":\"README.md\"}"}}

        event: response.completed
        data: {"type":"response.completed","response":{"usage":{"input_tokens":15,"output_tokens":9,"input_tokens_details":{"cached_tokens":10},"output_tokens_details":{"reasoning_tokens":3}}}}

    "#};

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer test-openai-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let wire = OpenAiWire::new(test_config(format!("{}/v1/", server.uri()))).unwrap();

    let req = Request {
        model: "gpt-6.2".into(),
        system: Some("You are concise.".into()),
        messages: vec![Message::user("Hi")],
        tools: vec![
            StubTool::new("read_file")
                .with_description("Read a file.")
                .spec(),
        ],
        max_output_tokens: Some(256),
        reasoning_effort: Some(ReasoningEffort::High),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    };

    let mut stream = wire.stream(req).await.unwrap();
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item.unwrap());
    }

    assert_eq!(
        events,
        vec![
            ResponseEvent::ReasoningDelta {
                text: "Thinking...".into(),
                signature: None,
                wire: Some(ProviderWire::OpenAi),
            },
            ResponseEvent::RedactedReasoning {
                data: "enc-blob-123".into(),
                wire: Some(ProviderWire::OpenAi),
            },
            ResponseEvent::TextDelta("Hello ".into()),
            ResponseEvent::TextDelta("world!".into()),
            ResponseEvent::ToolCall {
                id: "call_42".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "README.md"}),
                thought_signature: None,
                wire: Some(ProviderWire::OpenAi),
            },
            ResponseEvent::Usage(Usage {
                input_tokens: 5,
                output_tokens: 9,
                reasoning_tokens: 3,
                cache_read_tokens: 10,
                cache_write_tokens: 0,
            }),
            ResponseEvent::Done(StopReason::ToolUse),
        ]
    );
}

#[tokio::test]
async fn extra_headers_authorization_takes_precedence_over_api_key() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        event: response.completed
        data: {"type":"response.completed","response":{}}

    "#};

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer custom-extra-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let mut cfg = test_config(format!("{}/v1", server.uri()));
    cfg.extra_headers
        .insert("Authorization".into(), "Bearer custom-extra-token".into());

    let wire = OpenAiWire::new(cfg).unwrap();
    let req = Request {
        model: "gpt-6.2".into(),
        system: None,
        messages: vec![Message::user("ping")],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    };

    let mut stream = wire.stream(req).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
}

#[tokio::test]
async fn http_error_status_returns_client_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&server)
        .await;

    let wire = OpenAiWire::new(test_config(format!("{}/v1", server.uri()))).unwrap();
    let req = Request {
        model: "gpt-6.2".into(),
        system: None,
        messages: vec![Message::user("ping")],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    };

    let Err(err) = wire.stream(req).await else {
        panic!("401 response must fail");
    };
    assert!(matches!(
        err,
        ClientError::HttpStatus { status: 401, ref body } if body == "unauthorized"
    ));
}

#[tokio::test]
async fn function_call_missing_call_id_or_name_returns_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"response.output_item.done","item":{"type":"function_call","name":"read_file","arguments":"{}"}}

        data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"","name":"read_file","arguments":"{}"}}

        data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"","arguments":"{}"}}

        data: {"type":"response.completed","response":{}}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 4);
    for item in &events[..3] {
        assert!(matches!(item, Err(ClientError::StreamParse(_))));
    }
    assert!(matches!(
        events[3],
        Ok(ResponseEvent::Done(StopReason::EndTurn))
    ));
}

#[tokio::test]
async fn response_incomplete_and_max_output_tokens_map_stop_reasons() {
    let cases = [
        (
            "completed max_output_tokens",
            indoc! {r#"
                data: {"type":"response.completed","response":{"incomplete_details":{"reason":"max_output_tokens"}}}

            "#},
            false,
            StopReason::MaxTokens,
        ),
        (
            "incomplete max_output_tokens",
            indoc! {r#"
                data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}

            "#},
            true,
            StopReason::MaxTokens,
        ),
        (
            "incomplete content_filter",
            indoc! {r#"
                data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}

            "#},
            true,
            StopReason::Other("content_filter".into()),
        ),
        (
            "incomplete without details",
            indoc! {r#"
                data: {"type":"response.incomplete","response":{}}

            "#},
            true,
            StopReason::Other("incomplete".into()),
        ),
    ];

    for (label, chunk, saw_tool_call, expected) in cases {
        let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            OpenAiSseParser {
                saw_tool_call,
                saw_streamed_annotations: false,
                saw_terminal: false,
            },
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
        assert_eq!(
            events,
            vec![ResponseEvent::Done(expected)],
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn response_failed_and_error_events_return_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"response.failed","response":{"error":{"message":"rate limit exceeded"}}}

        data: {"type":"error","error":{"message":"internal error"}}

    "#};

    let mut events: Vec<_> = parse_sse_stream(futures_util::stream::iter([Ok::<_, ClientError>(
        chunk.as_bytes().to_vec(),
    )]))
    .collect()
    .await;

    let err1 = events.remove(0).unwrap_err();
    assert!(matches!(err1, ClientError::StreamParse(ref msg) if msg == "rate limit exceeded"));

    let err2 = events.remove(0).unwrap_err();
    assert!(matches!(err2, ClientError::StreamParse(ref msg) if msg == "internal error"));
}

#[test]
fn responses_request_only_sends_nonempty_prompt_cache_keys() {
    let mut req = replay_request();
    for key in [None, Some(""), Some("session-a")] {
        req.prompt_cache_key = key.map(str::to_owned);
        let encoded = serde_json::to_value(
            ResponsesRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
        )
        .unwrap();
        match key {
            None | Some("") => assert!(encoded.get("prompt_cache_key").is_none()),
            Some(value) => assert_eq!(encoded["prompt_cache_key"], value),
        }
    }
}

fn replay_request() -> Request {
    Request {
        model: "gpt-6.2".into(),
        system: Some("Use tools when needed.".into()),
        messages: vec![
            Message::user("Read Cargo.toml"),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::RedactedReasoning {
                        data: "enc-replay-blob".into(),
                        wire: None,
                    },
                    ContentBlock::ToolCall {
                        id: "call_99".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                        thought_signature: None,
                        wire: None,
                    },
                ],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    call_id: "call_99".into(),
                    content: "[workspace]".into(),
                    is_error: false,
                }],
            ),
        ],
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }],
        max_output_tokens: Some(512),
        reasoning_effort: Some(ReasoningEffort::Max),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    }
}

#[test]
fn tool_result_round_trip_request_serialization() {
    let req = replay_request();

    let encoded = serde_json::to_value(
        ResponsesRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
    insta::assert_json_snapshot!(encoded, @r#"
    {
      "include": [
        "reasoning.encrypted_content"
      ],
      "input": [
        {
          "content": "Read Cargo.toml",
          "role": "user",
          "type": "message"
        },
        {
          "encrypted_content": "enc-replay-blob",
          "summary": [],
          "type": "reasoning"
        },
        {
          "arguments": "{\"path\":\"Cargo.toml\"}",
          "call_id": "call_99",
          "name": "read_file",
          "status": "completed",
          "type": "function_call"
        },
        {
          "call_id": "call_99",
          "output": "[workspace]",
          "type": "function_call_output"
        }
      ],
      "instructions": "Use tools when needed.",
      "max_output_tokens": 512,
      "model": "gpt-6.2",
      "reasoning": {
        "effort": "max",
        "summary": "auto"
      },
      "store": false,
      "stream": true,
      "tools": [
        {
          "description": "Read a file.",
          "name": "read_file",
          "parameters": {
            "properties": {
              "path": {
                "type": "string"
              }
            },
            "required": [
              "path"
            ],
            "type": "object"
          },
          "type": "function"
        }
      ]
    }
    "#);
}

#[test]
fn maps_reasoning_effort_levels() {
    let cases = [
        (ReasoningEffort::Off, json!({ "effort": "none" }), None),
        (
            ReasoningEffort::Low,
            json!({ "effort": "low", "summary": "auto" }),
            Some(json!(["reasoning.encrypted_content"])),
        ),
        (
            ReasoningEffort::Medium,
            json!({ "effort": "medium", "summary": "auto" }),
            Some(json!(["reasoning.encrypted_content"])),
        ),
        (
            ReasoningEffort::High,
            json!({ "effort": "high", "summary": "auto" }),
            Some(json!(["reasoning.encrypted_content"])),
        ),
        (
            ReasoningEffort::Xhigh,
            json!({ "effort": "xhigh", "summary": "auto" }),
            Some(json!(["reasoning.encrypted_content"])),
        ),
        (
            ReasoningEffort::Max,
            json!({ "effort": "max", "summary": "auto" }),
            Some(json!(["reasoning.encrypted_content"])),
        ),
    ];

    for (effort, expected_reasoning, expected_include) in cases {
        let req = Request {
            model: "gpt-6.2".into(),
            system: None,
            messages: vec![Message::user("ping")],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: Some(effort),
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            prompt_cache_key: None,
        };
        let encoded = serde_json::to_value(
            ResponsesRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            encoded["reasoning"], expected_reasoning,
            "effort={effort:?}"
        );
        assert_eq!(
            encoded.get("include").cloned(),
            expected_include,
            "effort={effort:?}"
        );
    }
}

#[test]
fn serializes_supported_attachments_and_rejects_invalid_ones() {
    let req = Request {
        model: "gpt-6.3-astra".into(),
        system: None,
        messages: vec![Message::new(
            Role::User,
            vec![
                ContentBlock::text("Inspect these"),
                ContentBlock::Attachment {
                    media_type: "Image/PNG".into(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".into(),
                    },
                },
                ContentBlock::Attachment {
                    media_type: "application/pdf; name=spec.pdf".into(),
                    filename: Some("spec.pdf".into()),
                    source: AttachmentSource::Base64 {
                        data: "AAAA".into(),
                    },
                },
                ContentBlock::Attachment {
                    media_type: "application/pdf".into(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "AAAA".into(),
                    },
                },
            ],
        )],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    };

    let encoded = serde_json::to_value(
        ResponsesRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
    assert_eq!(encoded["input"][0]["type"], "message");
    assert_eq!(encoded["input"][0]["role"], "user");
    let content = &encoded["input"][0]["content"];
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[0]["text"], "Inspect these");
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[1]["image_url"], "data:image/png;base64,aGVsbG8=");
    assert_eq!(content[2]["type"], "input_file");
    assert_eq!(content[2]["filename"], "spec.pdf");
    assert_eq!(content[2]["file_data"], "data:application/pdf;base64,AAAA");
    assert_eq!(content[3]["type"], "input_file");
    assert_eq!(content[3]["filename"], "attachment.pdf");
    assert_eq!(content[3]["file_data"], "data:application/pdf;base64,AAAA");

    let invalid_cases = [
        (
            "image/png",
            AttachmentSource::BlobRef {
                sha256: "abc123".into(),
                size_bytes: 5,
            },
        ),
        (
            "audio/mp3",
            AttachmentSource::Base64 {
                data: "aGVsbG8=".into(),
            },
        ),
        (
            "image/",
            AttachmentSource::Base64 {
                data: "aGVsbG8=".into(),
            },
        ),
    ];
    for (media_type, source) in invalid_cases {
        let invalid_req = Request {
            messages: vec![Message::new(
                Role::User,
                vec![ContentBlock::Attachment {
                    media_type: media_type.into(),
                    filename: None,
                    source,
                }],
            )],
            ..req.clone()
        };
        let err = ResponsesRequest::from_request(&invalid_req, ProviderWireHints::default())
            .expect_err(media_type);
        assert!(
            matches!(err, ClientError::UnsupportedContent(_)),
            "media_type={media_type}"
        );
    }
}

#[test]
fn flushes_attachment_parts_around_non_message_blocks() {
    let req = Request {
        model: "gpt-6.3-astra".into(),
        system: None,
        messages: vec![Message::new(
            Role::Assistant,
            vec![
                ContentBlock::Attachment {
                    media_type: "image/png".into(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".into(),
                    },
                },
                ContentBlock::RedactedReasoning {
                    data: "enc-mid".into(),
                    wire: None,
                },
                ContentBlock::text("After reasoning"),
                ContentBlock::ToolCall {
                    id: "call_mid".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    thought_signature: None,
                    wire: None,
                },
            ],
        )],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    };
    let encoded = serde_json::to_value(
        ResponsesRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
    assert_eq!(encoded["input"][0]["type"], "message");
    assert_eq!(encoded["input"][0]["content"][0]["type"], "input_image");
    assert_eq!(encoded["input"][1]["type"], "reasoning");
    assert_eq!(encoded["input"][2]["type"], "message");
    assert_eq!(encoded["input"][2]["content"][0]["type"], "input_text");
    assert_eq!(encoded["input"][3]["type"], "function_call");
}

#[tokio::test]
async fn premature_eof_without_terminal_event_emits_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"response.output_text.delta","delta":"Partial"}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].as_ref().unwrap(),
        &ResponseEvent::TextDelta("Partial".into())
    );
    assert!(matches!(
        events[1],
        Err(ClientError::StreamParse(ref msg))
            if msg.contains("stream ended unexpectedly before completion")
    ));
}

#[tokio::test]
async fn typeless_error_envelopes_surface_provider_message_without_eof_error() {
    let cases = [
        (
            "object error message",
            indoc! {r#"
                data: {"error":{"message":"upstream overloaded","code":"overloaded","type":"server_error"}}

            "#},
            "upstream overloaded",
        ),
        (
            "object error code fallback",
            indoc! {r#"
                data: {"error":{"code":"rate_limit_exceeded"}}

            "#},
            "rate_limit_exceeded",
        ),
        (
            "object error type fallback",
            indoc! {r#"
                data: {"error":{"type":"invalid_request_error"}}

            "#},
            "invalid_request_error",
        ),
        (
            "string error envelope",
            indoc! {r#"
                data: {"error":"gateway timeout"}

            "#},
            "gateway timeout",
        ),
        (
            "event message with typeless error envelope",
            indoc! {r#"
                event: message
                data: {"error":{"message":"proxy error under default event"}}

            "#},
            "proxy error under default event",
        ),
    ];

    for (label, chunk, expected) in cases {
        let events = crate::client::collect_sse_chunks(
            vec![chunk.as_bytes().to_vec()],
            OpenAiSseParser::default(),
        )
        .await;
        assert_eq!(events.len(), 1, "case `{label}` should mark terminal");
        assert!(
            matches!(events[0], Err(ClientError::StreamParse(ref msg)) if msg == expected),
            "case `{label}` got {:?}",
            events[0]
        );
    }
}

#[tokio::test]
async fn sse_event_name_fallback_routes_typeless_frames() {
    let chunk = indoc! {r#"
        event: response.output_text.delta
        data: {"delta":"Hello"}

        event: error
        data: {"message":"proxy stream failure"}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].as_ref().unwrap(),
        &ResponseEvent::TextDelta("Hello".into())
    );
    assert!(matches!(
        events[1],
        Err(ClientError::StreamParse(ref msg)) if msg == "proxy stream failure"
    ));
}

#[tokio::test]
async fn typeless_metadata_frames_are_ignored_and_do_not_satisfy_terminal_eof() {
    let complete_chunk = indoc! {r#"
        data: {"id":"req_1","status":"queued"}

        data: {"type":"response.output_text.delta","delta":"Done"}

        data: {"type":"response.completed","response":{}}

    "#};

    let complete_events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![complete_chunk.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert_eq!(
        complete_events,
        vec![
            ResponseEvent::TextDelta("Done".into()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );

    let metadata_only = indoc! {r#"
        data: {"id":"req_2","status":"queued"}

    "#};
    let eof_events = crate::client::collect_sse_chunks(
        vec![metadata_only.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await;
    assert_eq!(eof_events.len(), 1);
    assert!(matches!(
        eof_events[0],
        Err(ClientError::StreamParse(ref msg))
            if msg.contains("stream ended unexpectedly before completion")
    ));
}

#[tokio::test]
async fn streams_web_search_call_and_url_citation_annotations() {
    let sse_body = indoc! {r#"
        event: response.output_item.done
        data: {"type":"response.output_item.done","item":{"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"oxide code"}}}

        event: response.output_text.delta
        data: {"type":"response.output_text.delta","delta":"See docs."}

        event: response.output_text.annotation.added
        data: {"type":"response.output_text.annotation.added","annotation":{"type":"url_citation","url":"https://example.test/docs","title":"Docs","start_index":0,"end_index":9}}

        event: response.completed
        data: {"type":"response.completed","response":{}}

    "#};

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![sse_body.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(events.len(), 5);
    assert!(matches!(
        &events[0],
        ResponseEvent::ServerToolUse { id, name, wire, .. }
            if id == "ws_1" && name == "web_search_call" && *wire == Some(ProviderWire::OpenAi)
    ));
    assert!(matches!(
        &events[1],
        ResponseEvent::ServerToolResult { tool_use_id, is_error, wire, .. }
            if tool_use_id == "ws_1" && !is_error && *wire == Some(ProviderWire::OpenAi)
    ));
    assert_eq!(events[2], ResponseEvent::TextDelta("See docs.".into()));
    assert_eq!(
        events[3],
        ResponseEvent::Citation(json!({
            "type": "url_citation",
            "url": "https://example.test/docs",
            "title": "Docs",
            "start_index": 0,
            "end_index": 9,
        }))
    );
    assert_eq!(events[4], ResponseEvent::Done(StopReason::EndTurn));
}

#[tokio::test]
async fn streams_failed_web_search_call_as_error_server_tool_result() {
    let sse_body = indoc! {r#"
        event: response.output_item.done
        data: {"type":"response.output_item.done","item":{"type":"web_search_call","id":"ws_fail","status":"failed","action":{"type":"search","query":"broken"}}}

        event: response.completed
        data: {"type":"response.completed","response":{}}

    "#};
    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![sse_body.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert!(matches!(
        &events[1],
        ResponseEvent::ServerToolResult {
            tool_use_id,
            is_error: true,
            wire: Some(ProviderWire::OpenAi),
            ..
        } if tool_use_id == "ws_fail"
    ));
}

#[test]
fn serializes_server_tools_extra_body_and_omits_stateless_server_tool_history() {
    let history = vec![
        Message::user("search"),
        Message::new(
            Role::Assistant,
            vec![
                ContentBlock::ServerToolUse {
                    id: "srv_a".into(),
                    name: "web_search".into(),
                    input: json!({ "query": "x" }),
                    wire: Some(ProviderWire::Anthropic),
                    extra: Map::new(),
                },
                ContentBlock::ServerToolResult {
                    tool_use_id: "srv_a".into(),
                    content: json!([]),
                    is_error: false,
                    wire: Some(ProviderWire::Anthropic),
                    extra: Map::new(),
                },
                ContentBlock::ServerToolUse {
                    id: "ws_1".into(),
                    name: "web_search_call".into(),
                    input: json!({ "query": "y" }),
                    wire: Some(ProviderWire::OpenAi),
                    extra: Map::new(),
                },
                ContentBlock::ServerToolResult {
                    tool_use_id: "ws_1".into(),
                    content: json!({ "status": "completed" }),
                    is_error: false,
                    wire: Some(ProviderWire::OpenAi),
                    extra: Map::new(),
                },
                ContentBlock::text("Done."),
            ],
        ),
    ];

    // Under store: false stateless requests, server-tool items are omitted even when
    // server_tools is enabled so server-generated IDs never trigger HTTP 400.
    let enabled_req = Request {
        model: TEST_MODEL.into(),
        system: None,
        messages: history,
        tools: Vec::new(),
        server_tools: vec![json!({ "type": "web_search_preview" })],
        extra_body: BTreeMap::from([("temperature".into(), json!(0.2))]),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    };
    let enabled_json: Value =
        serde_json::from_str(&serialize_request_json(&enabled_req).unwrap()).unwrap();
    assert_eq!(enabled_json["store"], json!(false));
    assert_eq!(enabled_json["temperature"], json!(0.2));
    assert_eq!(
        enabled_json["tools"][0],
        json!({ "type": "web_search_preview" })
    );
    let items = enabled_json["input"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[1]["role"], json!("assistant"));

    for key in ["model", "input", "instructions", "stream", "tools"] {
        let bad_req = Request {
            extra_body: BTreeMap::from([(key.into(), json!("bad"))]),
            ..enabled_req.clone()
        };
        assert!(matches!(
            serialize_request_json(&bad_req),
            Err(ClientError::InvalidExtraBodyKey(ref got)) if got == key
        ));
    }
}

#[tokio::test]
async fn malformed_function_call_item_emits_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":123,"name":"read","arguments":"{}"}}

        data: {"type":"response.completed","response":{}}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 2, "unexpected events: {events:?}");
    assert!(
        matches!(
            &events[0],
            Err(ClientError::StreamParse(msg)) if msg.contains("failed to parse function_call item")
        ),
        "expected StreamParse error first, got {:?}",
        events[0]
    );
    assert_eq!(
        events[1].as_ref().unwrap(),
        &ResponseEvent::Done(StopReason::EndTurn)
    );
}

#[test]
fn cross_provider_replay_omits_foreign_redacted_reasoning_blobs() {
    let req = Request {
        model: TEST_MODEL.into(),
        system: None,
        messages: vec![Message::new(
            Role::Assistant,
            vec![
                ContentBlock::RedactedReasoning {
                    data: "openai-blob".into(),
                    wire: Some(ProviderWire::OpenAi),
                },
                ContentBlock::RedactedReasoning {
                    data: "legacy-blob".into(),
                    wire: None,
                },
                ContentBlock::RedactedReasoning {
                    data: "anthropic-blob".into(),
                    wire: Some(ProviderWire::Anthropic),
                },
                ContentBlock::text("answer"),
            ],
        )],
        tools: Vec::new(),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    };

    let body: Value = serde_json::from_str(&serialize_request_json(&req).unwrap()).unwrap();
    assert_eq!(
        body["input"],
        json!([
            { "type": "reasoning", "summary": [], "encrypted_content": "openai-blob" },
            { "type": "reasoning", "summary": [], "encrypted_content": "legacy-blob" },
            { "type": "message", "role": "assistant", "content": "answer" }
        ])
    );
}
