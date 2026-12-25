use futures_util::StreamExt as _;
use indoc::{formatdoc, indoc};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::ProviderWire;
use crate::message::AttachmentSource;
use crate::test_support::test_provider_config;

fn test_config(base_url: String, api_key: Option<&str>) -> ProviderConfig {
    ProviderConfig {
        base_url: Some(base_url),
        api_key: api_key.map(str::to_owned),
        no_proxy: true,
        ..test_provider_config(ProviderWire::Anthropic)
    }
}

#[tokio::test]
async fn streams_thinking_signature_text_tool_use_and_usage() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        event: message_start
        data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","usage":{"input_tokens":25,"cache_read_input_tokens":12,"cache_creation_input_tokens":8,"output_tokens":1}}}

        event: content_block_start
        data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Checking README..."}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-xyz"}}

        event: content_block_stop
        data: {"type":"content_block_stop","index":0}

        event: content_block_start
        data: {"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"redacted-blob"}}

        event: content_block_stop
        data: {"type":"content_block_stop","index":1}

        event: content_block_start
        data: {"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Reading file."}}

        event: content_block_stop
        data: {"type":"content_block_stop","index":2}

        event: content_block_start
        data: {"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"tool_use_01","name":"read_file","input":{}}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"\"README.md\"}"}}

        event: content_block_stop
        data: {"type":"content_block_stop","index":3}

        event: message_delta
        data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":19,"output_tokens_details":{"thinking_tokens":7}}}

        event: message_stop
        data: {"type":"message_stop"}

    "#};

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "test-anthropic-key"))
        .and(header("anthropic-version", DEFAULT_ANTHROPIC_VERSION))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let wire = AnthropicWire::new(test_config(server.uri(), Some("test-anthropic-key")))
        .expect("wire should build");

    let req = Request {
        model: "claude-sonnet-5-5".into(),
        system: Some("Be concise.".into()),
        messages: vec![Message::user("Read README.md")],
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file.".into(),
            input_schema: serde_json::json!({"type": "object"}),
            deferred: false,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }],
        max_output_tokens: Some(1024),
        reasoning_effort: Some(ReasoningEffort::High),
        prompt_cache_key: None,
    };

    let mut stream = wire.stream(req).await.expect("stream should open");
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item.expect("event should succeed"));
    }

    assert_eq!(
        events,
        vec![
            ResponseEvent::ReasoningDelta {
                text: "Checking README...".into(),
                signature: None,
            },
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-xyz".into()),
            },
            ResponseEvent::RedactedReasoning("redacted-blob".into()),
            ResponseEvent::TextDelta("Reading file.".into()),
            ResponseEvent::ToolCall {
                id: "tool_use_01".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "README.md"}),
                thought_signature: None,
            },
            ResponseEvent::Usage(Usage {
                input_tokens: 25,
                output_tokens: 19,
                reasoning_tokens: 7,
                cache_read_tokens: 12,
                cache_write_tokens: 8,
            }),
            ResponseEvent::Done(StopReason::ToolUse),
        ]
    );
}

#[tokio::test]
async fn handles_max_tokens_stop_reason_and_v1_base_url() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        event: message_start
        data: {"type":"message_start","message":{"usage":{"input_tokens":10}}}

        event: content_block_start
        data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

        event: content_block_delta
        data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Truncated"}}

        event: content_block_stop
        data: {"type":"content_block_stop","index":0}

        event: message_delta
        data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":64}}

        event: message_stop
        data: {"type":"message_stop"}

    "#};

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let wire = AnthropicWire::new(test_config(format!("{}/v1/", server.uri()), Some("k")))
        .expect("wire should build");

    let req = Request {
        model: "claude-sonnet-5-5".into(),
        system: None,
        messages: vec![Message::user("Write a lot")],
        tools: Vec::new(),
        max_output_tokens: Some(64),
        reasoning_effort: None,
        prompt_cache_key: None,
    };

    let mut stream = wire.stream(req).await.expect("stream should open");
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item.expect("event should succeed"));
    }

    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("Truncated".into()),
            ResponseEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 64,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            ResponseEvent::Done(StopReason::MaxTokens),
        ]
    );
}

#[tokio::test]
async fn returns_http_status_error_on_non_success_response() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_string(r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#),
        )
        .mount(&server)
        .await;

    let wire =
        AnthropicWire::new(test_config(server.uri(), Some("bad-key"))).expect("wire should build");

    let req = Request {
        model: "claude-sonnet-5-5".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    };

    let Err(err) = wire.stream(req).await else {
        panic!("401 response must fail");
    };
    match err {
        ClientError::HttpStatus { status, body } => {
            assert_eq!(status, 401);
            assert!(body.contains("authentication_error"));
        }
        other => panic!("expected HttpStatus error, got {other:?}"),
    }
}

#[tokio::test]
async fn tool_use_uses_initial_input_when_no_deltas_arrive() {
    let chunk = indoc! {r#"
        data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_1","name":"get_weather","input":{"city":"Tokyo"}}}

        data: {"type":"content_block_stop","index":0}

        data: {"type":"message_stop"}

    "#};

    let events: Vec<ResponseEvent> =
        parse_sse_stream(futures_util::stream::iter([Ok::<_, ClientError>(
            chunk.as_bytes().to_vec(),
        )]))
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        events,
        vec![
            ResponseEvent::ToolCall {
                id: "tool_1".into(),
                name: "get_weather".into(),
                arguments: serde_json::json!({"city": "Tokyo"}),
                thought_signature: None,
            },
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[tokio::test]
async fn unclosed_tool_use_on_eof_emits_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_1","name":"read_file","input":{}}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

    "#};

    let mut events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
    )
    .await;
    let err = events.remove(0).unwrap_err();
    assert!(matches!(err, ClientError::StreamParse(ref msg) if msg.contains("read_file")));
}

#[tokio::test]
async fn sse_error_events_format_explicit_and_missing_fields() {
    let chunk = indoc! {r#"
        data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}

        data: {"type":"error","error":{}}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 2);

    let explicit = events[0].as_ref().unwrap_err();
    assert!(matches!(
        explicit,
        ClientError::StreamParse(msg)
            if msg == "Anthropic stream error (overloaded_error): Overloaded"
    ));

    let missing = events[1].as_ref().unwrap_err();
    assert!(matches!(
        missing,
        ClientError::StreamParse(msg)
            if msg == "Anthropic stream error (unknown_error): no error message"
    ));
}

#[tokio::test]
async fn sse_start_block_initial_payloads_and_unknown_variants() {
    let chunk = indoc! {r#"
        data: {"type":"ping"}

        data: {"type":"future_event"}

        data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Initial text"}}

        data: {"type":"content_block_stop","index":0}

        data: {"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"Initial thought","signature":"sig-init"}}

        data: {"type":"content_block_stop","index":1}

        data: {"type":"content_block_start","index":2,"content_block":{"type":"redacted_thinking","data":"opaque-init"}}

        data: {"type":"content_block_stop","index":2}

        data: {"type":"content_block_start","index":3,"content_block":{"type":"redacted_thinking","data":""}}

        data: {"type":"content_block_stop","index":3}

        data: {"type":"content_block_start","index":4,"content_block":{"type":"server_tool_use","id":"srv_1"}}

        data: {"type":"content_block_delta","index":4,"delta":{"type":"citations_delta","citation":{}}}

        data: {"type":"content_block_stop","index":4}

        data: {"type":"message_stop"}

    "#};

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("Initial text".into()),
            ResponseEvent::ReasoningDelta {
                text: "Initial thought".into(),
                signature: Some("sig-init".into()),
            },
            ResponseEvent::RedactedReasoning("opaque-init".into()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[tokio::test]
async fn malformed_tool_use_json_emits_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_bad","name":"broken_tool","input":{}}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

        data: {"type":"content_block_stop","index":0}

        data: {"type":"message_stop"}

    "#};

    let mut events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
    )
    .await;
    assert_eq!(events.len(), 2);
    let err = events.remove(0).unwrap_err();
    assert!(matches!(
        err,
        ClientError::StreamParse(ref msg)
            if msg.contains("failed to parse tool_use input JSON for `broken_tool`")
    ));
}

#[tokio::test]
async fn handles_stop_sequence_and_unknown_stop_reasons() {
    let cases = [
        ("stop_sequence", StopReason::StopSequence),
        ("pause_turn", StopReason::Other("pause_turn".into())),
    ];

    for (raw_reason, expected) in cases {
        let delta = json!({
            "type": "message_delta",
            "delta": { "stop_reason": raw_reason },
        });
        let stop = json!({ "type": "message_stop" });
        let chunk = formatdoc! {"
            data: {delta}

            data: {stop}

        "};
        let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
            vec![chunk.into_bytes()],
            AnthropicSseParser::default(),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
        assert_eq!(events, vec![ResponseEvent::Done(expected)]);
    }
}

fn replay_request() -> Request {
    Request {
        model: "claude-sonnet-5-5".into(),
        system: Some("You are helpful.".into()),
        messages: vec![
            Message::user("Read Cargo.toml"),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::Reasoning {
                        text: "Need to inspect Cargo.toml".into(),
                        signature: Some("sig-replay".into()),
                    },
                    ContentBlock::RedactedReasoning {
                        data: "redacted-replay-blob".into(),
                    },
                    ContentBlock::ToolCall {
                        id: "tool_use_99".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                        thought_signature: None,
                    },
                ],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    call_id: "tool_use_99".into(),
                    content: "[workspace]".into(),
                    is_error: true,
                }],
            ),
        ],
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file.".into(),
            input_schema: serde_json::json!({"type": "object"}),
            deferred: false,
            read_only: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }],
        max_output_tokens: None,
        reasoning_effort: Some(ReasoningEffort::Max),
        prompt_cache_key: None,
    }
}

#[test]
fn serializes_tool_result_and_thinking_replay_request() {
    let req = replay_request();

    let encoded = serde_json::to_value(AnthropicRequest::from_request(&req).unwrap()).unwrap();
    insta::assert_json_snapshot!(encoded, @r#"
    {
      "cache_control": {
        "type": "ephemeral"
      },
      "max_tokens": 16384,
      "messages": [
        {
          "content": [
            {
              "text": "Read Cargo.toml",
              "type": "text"
            }
          ],
          "role": "user"
        },
        {
          "content": [
            {
              "signature": "sig-replay",
              "thinking": "Need to inspect Cargo.toml",
              "type": "thinking"
            },
            {
              "data": "redacted-replay-blob",
              "type": "redacted_thinking"
            },
            {
              "id": "tool_use_99",
              "input": {
                "path": "Cargo.toml"
              },
              "name": "read_file",
              "type": "tool_use"
            }
          ],
          "role": "assistant"
        },
        {
          "content": [
            {
              "content": "[workspace]",
              "is_error": true,
              "tool_use_id": "tool_use_99",
              "type": "tool_result"
            }
          ],
          "role": "user"
        }
      ],
      "model": "claude-sonnet-5-5",
      "output_config": {
        "effort": "max"
      },
      "stream": true,
      "system": "You are helpful.",
      "thinking": {
        "display": "summarized",
        "type": "adaptive"
      },
      "tools": [
        {
          "description": "Read a file.",
          "input_schema": {
            "type": "object"
          },
          "name": "read_file"
        }
      ]
    }
    "#);
}

#[test]
fn maps_reasoning_effort_levels() {
    let cases = [
        (ReasoningEffort::Off, json!({ "type": "disabled" }), None),
        (
            ReasoningEffort::Low,
            json!({ "type": "adaptive", "display": "summarized" }),
            Some("low"),
        ),
        (
            ReasoningEffort::Medium,
            json!({ "type": "adaptive", "display": "summarized" }),
            Some("medium"),
        ),
        (
            ReasoningEffort::High,
            json!({ "type": "adaptive", "display": "summarized" }),
            Some("high"),
        ),
        (
            ReasoningEffort::Xhigh,
            json!({ "type": "adaptive", "display": "summarized" }),
            Some("xhigh"),
        ),
        (
            ReasoningEffort::Max,
            json!({ "type": "adaptive", "display": "summarized" }),
            Some("max"),
        ),
    ];

    for (effort, expected_thinking, expected_effort) in cases {
        let req = Request {
            model: "claude-sonnet-5-5".into(),
            system: None,
            messages: vec![Message::user("ping")],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: Some(effort),
            prompt_cache_key: None,
        };
        let encoded = serde_json::to_value(AnthropicRequest::from_request(&req).unwrap()).unwrap();
        assert_eq!(encoded["thinking"], expected_thinking, "effort={effort:?}");
        assert_eq!(
            encoded
                .get("output_config")
                .and_then(|cfg| cfg.get("effort"))
                .and_then(serde_json::Value::as_str),
            expected_effort,
            "effort={effort:?}"
        );
    }
}

#[test]
fn serializes_supported_attachments_and_rejects_invalid_ones() {
    let req = Request {
        model: "claude-sonnet-5-5".into(),
        system: None,
        messages: vec![Message::new(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: "Inspect these".into(),
                },
                ContentBlock::Attachment {
                    media_type: "Image/PNG".into(),
                    filename: Some("diagram.png".into()),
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
            ],
        )],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    };

    let encoded = serde_json::to_value(AnthropicRequest::from_request(&req).unwrap()).unwrap();
    let content = &encoded["messages"][0]["content"];
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "Inspect these");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["type"], "base64");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
    assert_eq!(content[1]["source"]["data"], "aGVsbG8=");
    assert_eq!(content[2]["type"], "document");
    assert_eq!(content[2]["source"]["type"], "base64");
    assert_eq!(content[2]["source"]["media_type"], "application/pdf");
    assert_eq!(content[2]["source"]["data"], "AAAA");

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
        let err = AnthropicRequest::from_request(&invalid_req).expect_err(media_type);
        assert!(
            matches!(err, ClientError::UnsupportedContent(_)),
            "media_type={media_type}"
        );
    }
}

#[tokio::test]
async fn premature_eof_without_message_stop_emits_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Partial"}}

        data: {"type":"content_block_stop","index":0}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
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

#[test]
fn skips_unsigned_reasoning_and_omits_empty_messages() {
    let req = Request {
        model: "claude-sonnet-5-5".into(),
        system: None,
        messages: vec![
            Message::user("hi"),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::Reasoning {
                    text: "unsigned-only thought".into(),
                    signature: None,
                }],
            ),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::Reasoning {
                        text: "unsigned thought".into(),
                        signature: None,
                    },
                    ContentBlock::Reasoning {
                        text: "signed thought".into(),
                        signature: Some("sig-valid".into()),
                    },
                    ContentBlock::Text {
                        text: "visible reply".into(),
                    },
                ],
            ),
        ],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    };

    let encoded = serde_json::to_value(AnthropicRequest::from_request(&req).unwrap()).unwrap();

    let messages = encoded["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"],
        json!([
            {
                "type": "thinking",
                "thinking": "signed thought",
                "signature": "sig-valid"
            },
            {
                "type": "text",
                "text": "visible reply"
            }
        ])
    );
}

#[tokio::test]
async fn concatenates_split_signature_deltas_and_separates_consecutive_thinking_blocks() {
    let chunk = indoc! {r#"
        data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"first thought"}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-1-"}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"part-b"}}

        data: {"type":"content_block_stop","index":0}

        data: {"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"","signature":""}}

        data: {"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"second thought"}}

        data: {"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"sig-2"}}

        data: {"type":"content_block_stop","index":1}

        data: {"type":"message_stop"}

    "#};

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(
        events,
        vec![
            ResponseEvent::ReasoningDelta {
                text: "first thought".into(),
                signature: None,
            },
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-1-part-b".into()),
            },
            ResponseEvent::ReasoningDelta {
                text: "second thought".into(),
                signature: None,
            },
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-2".into()),
            },
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[tokio::test]
async fn message_stop_flushes_pending_thinking_signature_without_content_block_stop() {
    let chunk = indoc! {r#"
        data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"thought"}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-tail"}}

        data: {"type":"message_stop"}

    "#};

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(
        events,
        vec![
            ResponseEvent::ReasoningDelta {
                text: "thought".into(),
                signature: None,
            },
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-tail".into()),
            },
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}
