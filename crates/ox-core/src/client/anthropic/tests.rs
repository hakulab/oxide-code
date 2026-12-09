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
            display_arg: None,
        }],
        max_output_tokens: Some(1024),
        reasoning_effort: Some(ReasoningEffort::High),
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
        vec![ResponseEvent::ToolCall {
            id: "tool_1".into(),
            name: "get_weather".into(),
            arguments: serde_json::json!({"city": "Tokyo"}),
            thought_signature: None,
        }]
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
        ]
    );
}

#[tokio::test]
async fn malformed_tool_use_json_emits_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_bad","name":"broken_tool","input":{}}}

        data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

        data: {"type":"content_block_stop","index":0}

    "#};

    let mut events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        AnthropicSseParser::default(),
    )
    .await;
    assert_eq!(events.len(), 1);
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

#[test]
fn serializes_tool_result_and_thinking_replay_request() {
    let req = Request {
        model: "claude-sonnet-5-5".into(),
        system: Some("You are helpful.".into()),
        messages: vec![
            Message::user("Read Cargo.toml"),
            Message {
                role: Role::Assistant,
                content: vec![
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
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    call_id: "tool_use_99".into(),
                    content: "[workspace]".into(),
                    is_error: true,
                }],
            },
        ],
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file.".into(),
            input_schema: serde_json::json!({"type": "object"}),
            deferred: false,
            display_arg: None,
        }],
        max_output_tokens: None,
        reasoning_effort: Some(ReasoningEffort::Max),
    };

    let encoded = serde_json::to_value(AnthropicRequest::from_request(&req).unwrap()).unwrap();
    assert_eq!(encoded["model"], "claude-sonnet-5-5");
    assert_eq!(encoded["max_tokens"], DEFAULT_MAX_TOKENS);
    assert_eq!(encoded["system"], "You are helpful.");
    assert_eq!(encoded["thinking"]["type"], "adaptive");
    assert_eq!(encoded["thinking"]["display"], "summarized");
    assert_eq!(encoded["output_config"]["effort"], "max");
    assert_eq!(encoded["cache_control"]["type"], "ephemeral");
    assert_eq!(encoded["stream"], true);

    let thinking = &encoded["messages"][1]["content"][0];
    assert_eq!(thinking["type"], "thinking");
    assert_eq!(thinking["thinking"], "Need to inspect Cargo.toml");
    assert_eq!(thinking["signature"], "sig-replay");

    let redacted = &encoded["messages"][1]["content"][1];
    assert_eq!(redacted["type"], "redacted_thinking");
    assert_eq!(redacted["data"], "redacted-replay-blob");

    let tool_use = &encoded["messages"][1]["content"][2];
    assert_eq!(tool_use["type"], "tool_use");
    assert_eq!(tool_use["id"], "tool_use_99");
    assert_eq!(tool_use["name"], "read_file");
    assert_eq!(tool_use["input"]["path"], "Cargo.toml");

    let tool_result = &encoded["messages"][2]["content"][0];
    assert_eq!(tool_result["type"], "tool_result");
    assert_eq!(tool_result["tool_use_id"], "tool_use_99");
    assert_eq!(tool_result["content"], "[workspace]");
    assert_eq!(tool_result["is_error"], true);

    assert_eq!(encoded["tools"][0]["name"], "read_file");
    assert_eq!(encoded["tools"][0]["input_schema"]["type"], "object");

    let mut xhigh_req = req.clone();
    xhigh_req.reasoning_effort = Some(ReasoningEffort::Xhigh);
    let xhigh_encoded =
        serde_json::to_value(AnthropicRequest::from_request(&xhigh_req).unwrap()).unwrap();
    assert_eq!(xhigh_encoded["output_config"]["effort"], "xhigh");

    let mut off_req = req;
    off_req.reasoning_effort = Some(ReasoningEffort::Off);
    let off_encoded =
        serde_json::to_value(AnthropicRequest::from_request(&off_req).unwrap()).unwrap();
    assert_eq!(off_encoded["thinking"]["type"], "disabled");
    assert!(off_encoded["thinking"].get("display").is_none());
    assert!(off_encoded.get("output_config").is_none());
}

#[test]
fn serializes_supported_attachments_and_rejects_invalid_ones() {
    let req = Request {
        model: "claude-sonnet-5-5".into(),
        system: None,
        messages: vec![Message {
            role: Role::User,
            content: vec![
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
        }],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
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
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Attachment {
                    media_type: media_type.into(),
                    filename: None,
                    source,
                }],
            }],
            ..req.clone()
        };
        let err = AnthropicRequest::from_request(&invalid_req).expect_err(media_type);
        assert!(
            matches!(err, ClientError::UnsupportedContent(_)),
            "media_type={media_type}"
        );
    }
}
