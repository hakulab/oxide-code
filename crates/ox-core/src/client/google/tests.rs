use std::collections::BTreeMap;

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::config::ProviderWire;
use crate::message::AttachmentSource;
use crate::test_support::{TEST_MODEL, test_provider_config};

#[tokio::test]
async fn streams_reasoning_text_tool_call_and_usage() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Thinking...","thought":true,"thoughtSignature":"sig-abc"}]}}]}

        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Hello ","thoughtSignature":"sig-text"}]}}]}

        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"world!"},{"functionCall":{"id":"call_42","name":"read_file","args":{"path":"README.md"}},"thoughtSignature":"sig-call-42"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":8,"thoughtsTokenCount":4,"cachedContentTokenCount":6}}

    "#};

    Mock::given(method("POST"))
        .and(path(
            "/v1beta/models/gemini-4-hydrogen:streamGenerateContent",
        ))
        .and(query_param("alt", "sse"))
        .and(header("x-goog-api-key", "test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let wire = GoogleWire::new(ProviderConfig {
        base_url: Some(format!("{}/v1beta", server.uri())),
        api_key: Some("test-key".into()),
        no_proxy: true,
        ..test_provider_config(ProviderWire::Google)
    })
    .unwrap();

    let req = Request {
        model: "gemini-4-hydrogen".into(),
        system: Some("You are concise.".into()),
        messages: vec![Message::user("Hi")],
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file.".into(),
            input_schema: serde_json::json!({"type": "object"}),
            deferred: false,
            read_only: false,
            display_arg: None,
        }],
        max_output_tokens: Some(256),
        reasoning_effort: Some(ReasoningEffort::Medium),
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
                signature: Some("sig-abc".into()),
            },
            ResponseEvent::TextDelta("Hello ".into()),
            ResponseEvent::TextDelta("world!".into()),
            ResponseEvent::ToolCall {
                id: "call_42".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "README.md"}),
                thought_signature: Some("sig-call-42".into()),
            },
            ResponseEvent::Usage(Usage {
                input_tokens: 6,
                output_tokens: 12,
                reasoning_tokens: 4,
                cache_read_tokens: 6,
                cache_write_tokens: 0,
            }),
            ResponseEvent::Done(StopReason::ToolUse),
        ]
    );
}

#[tokio::test]
async fn supports_bearer_auth_header() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}

    "#};

    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-4-neon:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .and(header("authorization", "Bearer dynamic-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let wire = GoogleWire::new(ProviderConfig {
        base_url: Some(format!("{}/v1beta", server.uri())),
        auth_command: Some(vec![
            "sh".into(),
            "-c".into(),
            "printf dynamic-token".into(),
        ]),
        no_proxy: true,
        ..test_provider_config(ProviderWire::Google)
    })
    .unwrap();

    let req = Request {
        model: "gemini-4-neon".into(),
        system: None,
        messages: vec![Message::user("ping")],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
    };

    let mut stream = wire.stream(req).await.unwrap();
    let mut texts = Vec::new();
    while let Some(item) = stream.next().await {
        if let ResponseEvent::TextDelta(text) = item.unwrap() {
            texts.push(text);
        }
    }
    assert_eq!(texts, vec!["ok"]);
}

#[tokio::test]
async fn extra_headers_auth_takes_precedence_over_api_key() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}

    "#};

    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-4-neon:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .and(header("authorization", "Bearer custom-header-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let mut extra_headers = BTreeMap::new();
    extra_headers.insert("Authorization".into(), "Bearer custom-header-token".into());

    let wire = GoogleWire::new(ProviderConfig {
        base_url: Some(format!("{}/v1beta", server.uri())),
        api_key: Some("ignored-api-key".into()),
        extra_headers,
        no_proxy: true,
        ..test_provider_config(ProviderWire::Google)
    })
    .unwrap();

    let req = Request {
        model: "gemini-4-neon".into(),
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

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    assert!(received[0].headers.get("x-goog-api-key").is_none());
}

#[tokio::test]
async fn tool_call_and_finish_reason_in_separate_chunks_yields_tool_use() {
    let chunk1 = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"read_file","args":{"path":"a.rs"}}}]}}]}

    "#};
    let chunk2 = indoc! {r#"
        data: {"candidates":[{"finishReason":"STOP"}]}

    "#};

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![chunk1.as_bytes().to_vec(), chunk2.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert_eq!(
        events,
        vec![
            ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                thought_signature: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]
    );
}

#[tokio::test]
async fn synthesizes_missing_tool_call_ids_and_maps_non_stop_finish_reasons() {
    let cases = [
        (
            "id-less args-less function calls with MAX_TOKENS",
            vec![
                indoc! {r#"
                    data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"list_dir"}}]}}]}

                "#},
                indoc! {r#"
                    data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"get_status"}}]},"finishReason":"MAX_TOKENS"}]}

                "#},
            ],
            vec![
                ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "list_dir".into(),
                    arguments: json!({}),
                    thought_signature: None,
                },
                ResponseEvent::ToolCall {
                    id: "call_2".into(),
                    name: "get_status".into(),
                    arguments: json!({}),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::MaxTokens),
            ],
        ),
        (
            "unknown finish reason maps to Other",
            vec![indoc! {r#"
                data: {"candidates":[{"finishReason":"SAFETY"}]}

            "#}],
            vec![ResponseEvent::Done(StopReason::Other("SAFETY".into()))],
        ),
    ];

    for (label, chunks, expected) in cases {
        let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
            chunks.into_iter().map(|c| c.as_bytes().to_vec()).collect(),
            GoogleSseParser::default(),
        )
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
        assert_eq!(events, expected, "case `{label}`");
    }
}

#[tokio::test]
async fn standalone_thought_signature_without_text_emits_reasoning_delta() {
    let chunk = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"thoughtSignature":"sig-only"}]}}]}

        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"","thought":true,"thoughtSignature":"sig-empty-text"}]},"finishReason":"STOP"}]}

    "#};

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert_eq!(
        events,
        vec![
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-only".into()),
            },
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-empty-text".into()),
            },
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[test]
fn tool_result_resolves_originating_tool_name() {
    let req = Request {
        model: "gemini-4-hydrogen".into(),
        system: None,
        messages: vec![
            Message::user("Read Cargo.toml"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::RedactedReasoning {
                        data: "ignored-by-google".into(),
                    },
                    ContentBlock::ToolCall {
                        id: "call_99".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                        thought_signature: Some("sig-replay-99".into()),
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
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: Some(ReasoningEffort::High),
    };

    let encoded = serde_json::to_value(GeminiRequest::from_request(&req).unwrap()).unwrap();
    insta::assert_json_snapshot!(encoded, @r#"
    {
      "contents": [
        {
          "parts": [
            {
              "text": "Read Cargo.toml"
            }
          ],
          "role": "user"
        },
        {
          "parts": [
            {
              "functionCall": {
                "args": {
                  "path": "Cargo.toml"
                },
                "id": "call_99",
                "name": "read_file"
              },
              "thoughtSignature": "sig-replay-99"
            }
          ],
          "role": "model"
        },
        {
          "parts": [
            {
              "functionResponse": {
                "id": "call_99",
                "name": "read_file",
                "response": {
                  "output": "[workspace]"
                }
              }
            }
          ],
          "role": "user"
        }
      ],
      "generationConfig": {
        "thinkingConfig": {
          "includeThoughts": true,
          "thinkingLevel": "HIGH"
        }
      }
    }
    "#);
}

#[test]
fn serializes_reasoning_block_with_thought_flag_and_signature() {
    let req = Request {
        model: TEST_MODEL.into(),
        system: None,
        messages: vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    text: "step by step".into(),
                    signature: Some("sig-reason".into()),
                },
                ContentBlock::Reasoning {
                    text: "plain thought".into(),
                    signature: None,
                },
            ],
        }],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
    };

    let encoded = serde_json::to_value(GeminiRequest::from_request(&req).unwrap()).unwrap();
    let parts = &encoded["contents"][0]["parts"];
    assert_eq!(
        parts[0],
        json!({
            "text": "step by step",
            "thought": true,
            "thoughtSignature": "sig-reason",
        })
    );
    assert_eq!(
        parts[1],
        json!({
            "text": "plain thought",
            "thought": true,
        })
    );
}

#[test]
fn maps_reasoning_effort_levels() {
    let cases = [
        (ReasoningEffort::Off, json!({ "thinkingBudget": 0 })),
        (
            ReasoningEffort::Low,
            json!({ "thinkingLevel": "LOW", "includeThoughts": true }),
        ),
        (
            ReasoningEffort::Medium,
            json!({ "thinkingLevel": "MEDIUM", "includeThoughts": true }),
        ),
        (
            ReasoningEffort::High,
            json!({ "thinkingLevel": "HIGH", "includeThoughts": true }),
        ),
        (
            ReasoningEffort::Xhigh,
            json!({ "thinkingLevel": "XHIGH", "includeThoughts": true }),
        ),
        (
            ReasoningEffort::Max,
            json!({ "thinkingLevel": "XHIGH", "includeThoughts": true }),
        ),
    ];

    for (effort, expected_thinking) in cases {
        let req = Request {
            model: "gemini-4-hydrogen".into(),
            system: None,
            messages: vec![Message::user("ping")],
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning_effort: Some(effort),
        };
        let encoded = serde_json::to_value(GeminiRequest::from_request(&req).unwrap()).unwrap();
        assert_eq!(
            encoded["generationConfig"]["thinkingConfig"], expected_thinking,
            "effort={effort:?}"
        );
    }
}

#[test]
fn serializes_supported_attachments_and_rejects_invalid_ones() {
    let req = Request {
        model: "gemini-4-carbon".into(),
        system: None,
        messages: vec![Message {
            role: Role::User,
            content: vec![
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
                        data: "BBBB".into(),
                    },
                },
                ContentBlock::Attachment {
                    media_type: "audio/mp3".into(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "SUQz".into(),
                    },
                },
                ContentBlock::Attachment {
                    media_type: "video/mp4".into(),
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

    let encoded = serde_json::to_value(GeminiRequest::from_request(&req).unwrap()).unwrap();
    let parts = &encoded["contents"][0]["parts"];
    assert_eq!(parts[0]["inlineData"]["mimeType"], "image/png");
    assert_eq!(parts[0]["inlineData"]["data"], "aGVsbG8=");
    assert_eq!(parts[1]["inlineData"]["mimeType"], "application/pdf");
    assert_eq!(parts[1]["inlineData"]["data"], "BBBB");
    assert_eq!(parts[2]["inlineData"]["mimeType"], "audio/mp3");
    assert_eq!(parts[2]["inlineData"]["data"], "SUQz");
    assert_eq!(parts[3]["inlineData"]["mimeType"], "video/mp4");
    assert_eq!(parts[3]["inlineData"]["data"], "AAAA");

    let invalid_cases = [
        (
            "image/png",
            AttachmentSource::BlobRef {
                sha256: "abc123".into(),
                size_bytes: 5,
            },
        ),
        (
            "application/zip",
            AttachmentSource::Base64 {
                data: "UEsDBAo=".into(),
            },
        ),
        (
            "audio/",
            AttachmentSource::Base64 {
                data: "SUQz".into(),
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
        let err = GeminiRequest::from_request(&invalid_req).expect_err(media_type);
        assert!(
            matches!(err, ClientError::UnsupportedContent(_)),
            "media_type={media_type}"
        );
    }
}

#[tokio::test]
async fn premature_eof_without_finish_reason_emits_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].as_ref().unwrap(),
        &ResponseEvent::TextDelta("partial".into())
    );
    assert!(matches!(
        events[1],
        Err(ClientError::StreamParse(ref msg))
            if msg.contains("stream ended unexpectedly before completion")
    ));
}
