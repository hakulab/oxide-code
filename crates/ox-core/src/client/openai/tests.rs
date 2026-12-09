use futures_util::StreamExt as _;
use indoc::indoc;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::ProviderWire;
use crate::test_support::test_provider_config;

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
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file.".into(),
            input_schema: serde_json::json!({"type": "object"}),
            deferred: false,
            display_arg: None,
        }],
        max_output_tokens: Some(256),
        reasoning_effort: Some(ReasoningEffort::High),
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
            },
            ResponseEvent::RedactedReasoning("enc-blob-123".into()),
            ResponseEvent::TextDelta("Hello ".into()),
            ResponseEvent::TextDelta("world!".into()),
            ResponseEvent::ToolCall {
                id: "call_42".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "README.md"}),
                thought_signature: None,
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

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        OpenAiSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 3);
    for item in events {
        assert!(matches!(item, Err(ClientError::StreamParse(_))));
    }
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
            OpenAiSseParser { saw_tool_call },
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
fn tool_result_round_trip_request_serialization() {
    let req = Request {
        model: "gpt-6.2".into(),
        system: Some("Use tools when needed.".into()),
        messages: vec![
            Message::user("Read Cargo.toml"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::RedactedReasoning {
                        data: "enc-replay-blob".into(),
                    },
                    ContentBlock::ToolCall {
                        id: "call_99".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                        thought_signature: None,
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    call_id: "call_99".into(),
                    content: "[workspace]".into(),
                    is_error: false,
                }],
            },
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
            display_arg: None,
        }],
        max_output_tokens: Some(512),
        reasoning_effort: Some(ReasoningEffort::Max),
    };

    let encoded = serde_json::to_value(ResponsesRequest::from_request(&req).unwrap()).unwrap();
    assert_eq!(encoded["model"], "gpt-6.2");
    assert_eq!(encoded["instructions"], "Use tools when needed.");
    assert_eq!(encoded["max_output_tokens"], 512);
    assert_eq!(encoded["reasoning"]["effort"], "max");
    assert_eq!(encoded["reasoning"]["summary"], "auto");
    assert_eq!(encoded["include"][0], "reasoning.encrypted_content");
    assert_eq!(encoded["store"], false);
    assert_eq!(encoded["stream"], true);
    assert_eq!(encoded["tools"][0]["type"], "function");
    assert_eq!(encoded["tools"][0]["name"], "read_file");

    assert_eq!(encoded["input"][0]["type"], "message");
    assert_eq!(encoded["input"][0]["role"], "user");
    assert_eq!(encoded["input"][0]["content"], "Read Cargo.toml");

    assert_eq!(encoded["input"][1]["type"], "reasoning");
    assert_eq!(encoded["input"][1]["summary"], serde_json::json!([]));
    assert_eq!(encoded["input"][1]["encrypted_content"], "enc-replay-blob");

    assert_eq!(encoded["input"][2]["type"], "function_call");
    assert_eq!(encoded["input"][2]["call_id"], "call_99");
    assert_eq!(encoded["input"][2]["name"], "read_file");
    assert_eq!(encoded["input"][2]["arguments"], r#"{"path":"Cargo.toml"}"#);
    assert_eq!(encoded["input"][2]["status"], "completed");

    assert_eq!(encoded["input"][3]["type"], "function_call_output");
    assert_eq!(encoded["input"][3]["call_id"], "call_99");
    assert_eq!(encoded["input"][3]["output"], "[workspace]");

    let mut off_req = req;
    off_req.reasoning_effort = Some(ReasoningEffort::Off);
    let off_encoded =
        serde_json::to_value(ResponsesRequest::from_request(&off_req).unwrap()).unwrap();
    assert_eq!(off_encoded["reasoning"]["effort"], "none");
    assert!(off_encoded["reasoning"].get("summary").is_none());
    assert!(off_encoded.get("include").is_none());
}

#[test]
fn serializes_supported_attachments_and_rejects_invalid_ones() {
    let req = Request {
        model: "gpt-6.2-astra".into(),
        system: None,
        messages: vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "Inspect these".into(),
                },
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
        }],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
    };

    let encoded = serde_json::to_value(ResponsesRequest::from_request(&req).unwrap()).unwrap();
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
        let err = ResponsesRequest::from_request(&invalid_req).expect_err(media_type);
        assert!(
            matches!(err, ClientError::UnsupportedContent(_)),
            "media_type={media_type}"
        );
    }
}

#[test]
fn flushes_attachment_parts_around_non_message_blocks() {
    let req = Request {
        model: "gpt-6.2-astra".into(),
        system: None,
        messages: vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Attachment {
                    media_type: "image/png".into(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".into(),
                    },
                },
                ContentBlock::RedactedReasoning {
                    data: "enc-mid".into(),
                },
                ContentBlock::Text {
                    text: "After reasoning".into(),
                },
                ContentBlock::ToolCall {
                    id: "call_mid".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "a.rs"}),
                    thought_signature: None,
                },
            ],
        }],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
    };
    let encoded = serde_json::to_value(ResponsesRequest::from_request(&req).unwrap()).unwrap();
    assert_eq!(encoded["input"][0]["type"], "message");
    assert_eq!(encoded["input"][0]["content"][0]["type"], "input_image");
    assert_eq!(encoded["input"][1]["type"], "reasoning");
    assert_eq!(encoded["input"][2]["type"], "message");
    assert_eq!(encoded["input"][2]["content"][0]["type"], "input_text");
    assert_eq!(encoded["input"][3]["type"], "function_call");
}
