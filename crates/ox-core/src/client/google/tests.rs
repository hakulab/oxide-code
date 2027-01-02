use std::collections::BTreeMap;

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::client::Wire as _;
use crate::config::{ProviderConfig, ProviderWire};
use crate::message::AttachmentSource;
use crate::test_support::{StubTool, TEST_MODEL, test_provider_config};
use crate::tools::Tool as _;

#[tokio::test]
async fn streams_reasoning_text_tool_call_and_usage() {
    let server = MockServer::start().await;

    let sse_body = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Thinking...","thought":true,"thoughtSignature":"sig-abc"}]}}]}

        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Hello ","thoughtSignature":"sig-text"}]}}]}

        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"world!"},{"functionCall":{"id":"call_42","name":"read_file","args":{"path":"README.md"}},"thoughtSignature":"sig-call-42"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":8,"thoughtsTokenCount":4,"cachedContentTokenCount":6}}

    "#};

    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-helium:streamGenerateContent"))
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
        model: "gemini-helium".into(),
        system: Some("You are concise.".into()),
        messages: vec![Message::user("Hi")],
        tools: vec![
            StubTool::new("read_file")
                .with_description("Read a file.")
                .spec(),
        ],
        max_output_tokens: Some(256),
        reasoning_effort: Some(ReasoningEffort::Medium),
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
                signature: Some("sig-abc".into()),
                wire: Some(ProviderWire::Google),
            },
            ResponseEvent::TextDelta("Hello ".into()),
            ResponseEvent::TextDelta("world!".into()),
            ResponseEvent::ToolCall {
                id: "call_42".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": "README.md"}),
                thought_signature: Some("sig-call-42".into()),
                wire: Some(ProviderWire::Google),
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
async fn empty_api_key_file_falls_back_to_bearer_auth_command() {
    let server = MockServer::start().await;
    let empty_key_file = tempfile::NamedTempFile::new().expect("create empty key file");

    let sse_body = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}

    "#};

    Mock::given(method("POST"))
        .and(path(format!(
            "/v1beta/models/{TEST_MODEL}:streamGenerateContent"
        )))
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
        api_key_file: Some(empty_key_file.path().to_path_buf()),
        auth_command: Some(vec!["printf".into(), "dynamic-token".into()]),
        no_proxy: true,
        ..test_provider_config(ProviderWire::Google)
    })
    .unwrap();

    let req = Request {
        model: TEST_MODEL.into(),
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
    let mut texts = Vec::new();
    while let Some(item) = stream.next().await {
        if let ResponseEvent::TextDelta(text) = item.unwrap() {
            texts.push(text);
        }
    }
    assert_eq!(texts, vec!["ok"]);
    let received = server.received_requests().await.unwrap();
    assert!(!received[0].headers.contains_key("x-goog-api-key"));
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
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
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
                wire: Some(ProviderWire::Google),
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]
    );
}

#[tokio::test]
async fn synthesizes_missing_tool_call_ids_and_maps_non_stop_finish_reasons() {
    let omitted_id_events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![
            indoc! {r#"
                data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"list_dir"}}]}}]}

            "#}
            .as_bytes()
            .to_vec(),
            indoc! {r#"
                data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"get_status"}}]},"finishReason":"MAX_TOKENS"}]}

            "#}
            .as_bytes()
            .to_vec(),
        ],
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(omitted_id_events.len(), 3);
    let first_id = match &omitted_id_events[0] {
        ResponseEvent::ToolCall {
            id,
            name,
            arguments,
            thought_signature,
            wire: Some(ProviderWire::Google),
        } => {
            assert!(id.starts_with("call_"), "unexpected synthetic id `{id}`");
            assert_eq!(name, "list_dir");
            assert_eq!(arguments, &json!({}));
            assert_eq!(thought_signature, &None);
            id.clone()
        }
        other => panic!("expected first ToolCall, got {other:?}"),
    };
    let second_id = match &omitted_id_events[1] {
        ResponseEvent::ToolCall {
            id,
            name,
            arguments,
            thought_signature,
            wire: Some(ProviderWire::Google),
        } => {
            assert!(id.starts_with("call_"), "unexpected synthetic id `{id}`");
            assert_eq!(name, "get_status");
            assert_eq!(arguments, &json!({}));
            assert_eq!(thought_signature, &None);
            id.clone()
        }
        other => panic!("expected second ToolCall, got {other:?}"),
    };
    assert_ne!(first_id, second_id);
    assert_eq!(
        omitted_id_events[2],
        ResponseEvent::Done(StopReason::MaxTokens)
    );

    let safety_chunk = indoc! {r#"
        data: {"candidates":[{"finishReason":"SAFETY"}]}

    "#};
    let safety_events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![safety_chunk.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    assert_eq!(
        safety_events,
        vec![ResponseEvent::Done(StopReason::Other("SAFETY".into()))]
    );
}

#[tokio::test]
async fn multi_turn_omitted_tool_call_ids_and_legacy_duplicate_id_replay() {
    let turn1_chunk = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"read","args":{"path":"a.txt"}}}]},"finishReason":"STOP"}]}

    "#};
    let turn1_events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![turn1_chunk.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();
    let turn2_chunk = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"bash","args":{"command":"ls"}}}]},"finishReason":"STOP"}]}

    "#};
    let turn2_events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![turn2_chunk.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    let id1 = match &turn1_events[0] {
        ResponseEvent::ToolCall { id, name, .. } => {
            assert_eq!(name, "read");
            id.clone()
        }
        other => panic!("expected turn 1 ToolCall, got {other:?}"),
    };
    let id2 = match &turn2_events[0] {
        ResponseEvent::ToolCall { id, name, .. } => {
            assert_eq!(name, "bash");
            id.clone()
        }
        other => panic!("expected turn 2 ToolCall, got {other:?}"),
    };
    assert_ne!(
        id1, id2,
        "synthetic tool-call IDs must be unique across turns"
    );

    let replay_req = two_tool_turn_request("Inspect workspace", &id1, &id2);
    let encoded = serde_json::to_value(
        GeminiRequest::from_request(&replay_req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        encoded["contents"][2]["parts"][0]["functionResponse"]["id"],
        id1
    );
    assert_eq!(
        encoded["contents"][2]["parts"][0]["functionResponse"]["name"],
        "read"
    );
    assert_eq!(
        encoded["contents"][4]["parts"][0]["functionResponse"]["id"],
        id2
    );
    assert_eq!(
        encoded["contents"][4]["parts"][0]["functionResponse"]["name"],
        "bash"
    );

    // Legacy persisted history with duplicate synthetic IDs still pairs each ToolResult with its
    // preceding ToolCall.
    let legacy_req = two_tool_turn_request("Legacy session", "call_1", "call_1");
    let legacy_encoded = serde_json::to_value(
        GeminiRequest::from_request(&legacy_req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        legacy_encoded["contents"][2]["parts"][0]["functionResponse"]["name"],
        "read"
    );
    assert_eq!(
        legacy_encoded["contents"][4]["parts"][0]["functionResponse"]["name"],
        "bash"
    );
}

fn two_tool_turn_request(prompt: &str, id1: &str, id2: &str) -> Request {
    Request {
        model: TEST_MODEL.into(),
        system: None,
        messages: vec![
            Message::user(prompt),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolCall {
                    id: id1.into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                    thought_signature: None,
                    wire: None,
                }],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    call_id: id1.into(),
                    content: "contents".into(),
                    is_error: false,
                }],
            ),
            Message::new(
                Role::Assistant,
                vec![ContentBlock::ToolCall {
                    id: id2.into(),
                    name: "bash".into(),
                    arguments: json!({"command": "ls"}),
                    thought_signature: None,
                    wire: None,
                }],
            ),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    call_id: id2.into(),
                    content: "a.txt".into(),
                    is_error: false,
                }],
            ),
        ],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    }
}

#[tokio::test]
async fn multi_chunk_usage_metadata_emits_single_final_usage_before_done() {
    let chunks = vec![
        indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Hello "}]}}],"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":2,"cachedContentTokenCount":20}}

        "#},
        indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"world"}]}}],"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":5,"thoughtsTokenCount":1,"cachedContentTokenCount":20}}

        "#},
        indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"!"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":10,"thoughtsTokenCount":3,"cachedContentTokenCount":20}}

        "#},
    ];

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        chunks.into_iter().map(|c| c.as_bytes().to_vec()).collect(),
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("Hello ".into()),
            ResponseEvent::TextDelta("world".into()),
            ResponseEvent::TextDelta("!".into()),
            ResponseEvent::Usage(Usage {
                input_tokens: 80,
                output_tokens: 13,
                reasoning_tokens: 3,
                cache_read_tokens: 20,
                cache_write_tokens: 0,
            }),
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[tokio::test]
async fn trailing_usage_metadata_after_finish_reason_flushes_on_eof() {
    let chunks = vec![
        indoc! {r#"
            data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Done"}]},"finishReason":"STOP"}]}

        "#},
        indoc! {r#"
            data: {"usageMetadata":{"promptTokenCount":120,"candidatesTokenCount":15,"thoughtsTokenCount":4,"cachedContentTokenCount":30}}

        "#},
    ];

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        chunks.into_iter().map(|c| c.as_bytes().to_vec()).collect(),
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(
        events,
        vec![
            ResponseEvent::TextDelta("Done".into()),
            ResponseEvent::Done(StopReason::EndTurn),
            ResponseEvent::Usage(Usage {
                input_tokens: 90,
                output_tokens: 19,
                reasoning_tokens: 4,
                cache_read_tokens: 30,
                cache_write_tokens: 0,
            }),
        ]
    );
}

#[tokio::test]
async fn standalone_thought_signature_without_text_emits_reasoning_delta() {
    let chunk = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"thoughtSignature":"sig-only"}]}}]}

        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"","thoughtSignature":"sig-empty-no-flag"}]}}]}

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
                wire: Some(ProviderWire::Google),
            },
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-empty-no-flag".into()),
                wire: Some(ProviderWire::Google),
            },
            ResponseEvent::ReasoningDelta {
                text: String::new(),
                signature: Some("sig-empty-text".into()),
                wire: Some(ProviderWire::Google),
            },
            ResponseEvent::Done(StopReason::EndTurn),
        ]
    );
}

#[test]
fn tool_result_resolves_originating_tool_name() {
    let req = Request {
        model: "gemini-helium".into(),
        system: None,
        messages: vec![
            Message::user("Read Cargo.toml"),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::RedactedReasoning {
                        data: "ignored-by-google".into(),
                        wire: None,
                    },
                    ContentBlock::ToolCall {
                        id: "call_99".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "Cargo.toml"}),
                        thought_signature: Some("sig-replay-99".into()),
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
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: Some(ReasoningEffort::High),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    };

    let encoded = serde_json::to_value(
        GeminiRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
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
        messages: vec![Message::new(
            Role::Assistant,
            vec![
                ContentBlock::Reasoning {
                    text: "step by step".into(),
                    signature: Some("sig-reason".into()),
                    wire: None,
                },
                ContentBlock::Reasoning {
                    text: "plain thought".into(),
                    signature: None,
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
        GeminiRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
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
            model: "gemini-helium".into(),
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
            GeminiRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
        )
        .unwrap();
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
        messages: vec![Message::new(
            Role::User,
            vec![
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
        )],
        tools: Vec::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        prompt_cache_key: None,
    };

    let encoded = serde_json::to_value(
        GeminiRequest::from_request(&req, ProviderWireHints::default()).unwrap(),
    )
    .unwrap();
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
        let err = GeminiRequest::from_request(&invalid_req, ProviderWireHints::default())
            .expect_err(media_type);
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

#[tokio::test]
async fn mid_stream_error_frame_emits_terminal_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}

        data: {"error":{"code":503,"status":"UNAVAILABLE","message":"The model is overloaded."}}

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
            if msg.contains("UNAVAILABLE")
                && msg.contains("503")
                && msg.contains("The model is overloaded.")
    ));
}

#[tokio::test]
async fn prompt_feedback_block_reason_emits_terminal_stream_parse_error() {
    let chunk = indoc! {r#"
        data: {"promptFeedback":{"blockReason":"SAFETY","blockReasonMessage":"Blocked by policy"}}

    "#};

    let events = crate::client::collect_sse_chunks(
        vec![chunk.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await;

    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        Err(ClientError::StreamParse(ref msg))
            if msg.contains("SAFETY") && msg.contains("Blocked by policy")
    ));
}

#[test]
fn endpoint_validates_model_identifier_and_rejects_url_injection() {
    let base = "https://example.test/v1beta";
    let make_req = |model: &str| Request {
        model: model.to_owned(),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    };

    for valid in ["gemini-helium", "model_v1.2@20260101", "a.b-c_d"] {
        let url = GoogleCodec::endpoint(base, &make_req(valid)).expect("valid model id");
        assert_eq!(
            url,
            format!("{base}/models/{valid}:streamGenerateContent?alt=sse"),
            "valid model `{valid}`"
        );
    }

    for invalid in [
        "",
        ".",
        "..",
        "../v1beta/files#",
        "a/b",
        "a?x=1",
        "a#frag",
        "model name",
    ] {
        let err = GoogleCodec::endpoint(base, &make_req(invalid)).expect_err("invalid model id");
        assert!(
            matches!(err, ClientError::InvalidModel(ref got) if got == invalid),
            "expected InvalidModel for `{invalid}`, got {err:?}"
        );
    }
}

#[tokio::test]
async fn streams_google_search_grounding_metadata_and_deduplicates_citations() {
    let sse_body = indoc! {r#"
        data: {"candidates":[{"content":{"role":"model","parts":[{"text":"Grounded answer."}]},"groundingMetadata":{"webSearchQueries":["rust edition"],"groundingChunks":[{"web":{"uri":"https://example.test/a","title":"Page A"}},{"web":{"uri":"https://example.test/a","title":"Page A"}}]},"finishReason":"STOP"}]}

    "#};

    let events: Vec<ResponseEvent> = crate::client::collect_sse_chunks(
        vec![sse_body.as_bytes().to_vec()],
        GoogleSseParser::default(),
    )
    .await
    .into_iter()
    .map(Result::unwrap)
    .collect();

    assert_eq!(events.len(), 5);
    assert_eq!(
        events[0],
        ResponseEvent::TextDelta("Grounded answer.".into())
    );
    assert_eq!(
        events[1],
        ResponseEvent::Citation(json!({
            "type": "google_grounding",
            "url": "https://example.test/a",
            "title": "Page A",
        }))
    );
    assert!(matches!(
        &events[2],
        ResponseEvent::ServerToolUse { name, input, wire, .. }
            if name == "google_search"
                && input == &json!({ "queries": ["rust edition"] })
                && *wire == Some(ProviderWire::Google)
    ));
    assert!(matches!(
        &events[3],
        ResponseEvent::ServerToolResult {
            is_error: false,
            wire: Some(ProviderWire::Google),
            ..
        }
    ));
    assert_eq!(events[4], ResponseEvent::Done(StopReason::EndTurn));
}

#[test]
fn serializes_google_server_tools_extra_body_and_strips_server_tool_history() {
    let req = Request {
        model: TEST_MODEL.into(),
        system: None,
        messages: vec![
            Message::user("search"),
            Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::ServerToolUse {
                        id: "srv_1".into(),
                        name: "web_search".into(),
                        input: json!({ "query": "rust" }),
                        wire: Some(ProviderWire::Anthropic),
                        extra: Map::new(),
                    },
                    ContentBlock::ServerToolResult {
                        tool_use_id: "srv_1".into(),
                        content: json!([]),
                        is_error: false,
                        wire: Some(ProviderWire::Anthropic),
                        extra: Map::new(),
                    },
                    ContentBlock::Text {
                        text: "Answer.".into(),
                        citations: vec![json!({ "type": "web_search_result_location" })],
                    },
                ],
            ),
        ],
        tools: Vec::new(),
        server_tools: vec![json!({ "googleSearch": {} })],
        extra_body: BTreeMap::from([("cachedContent".into(), json!("cachedContents/123"))]),
        max_output_tokens: None,
        reasoning_effort: None,
        prompt_cache_key: None,
    };

    let body: Value = serde_json::from_str(&serialize_request_json(&req).unwrap()).unwrap();
    assert_eq!(body["tools"][0], json!({ "googleSearch": {} }));
    assert_eq!(body["cachedContent"], json!("cachedContents/123"));
    let parts = body["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0], json!({ "text": "Answer." }));

    for key in ["contents", "systemInstruction", "tools"] {
        let bad_req = Request {
            extra_body: BTreeMap::from([(key.into(), json!("bad"))]),
            ..req.clone()
        };
        assert!(matches!(
            serialize_request_json(&bad_req),
            Err(ClientError::InvalidExtraBodyKey(ref got)) if got == key
        ));
    }
}

#[test]
fn cross_provider_replay_omits_foreign_thought_signatures() {
    let req = Request {
        model: TEST_MODEL.into(),
        system: None,
        messages: vec![Message::new(
            Role::Assistant,
            vec![
                ContentBlock::Reasoning {
                    text: "google thought".into(),
                    signature: Some("sig-google".into()),
                    wire: Some(ProviderWire::Google),
                },
                ContentBlock::Reasoning {
                    text: "legacy thought".into(),
                    signature: Some("sig-legacy".into()),
                    wire: None,
                },
                ContentBlock::Reasoning {
                    text: "anthropic thought".into(),
                    signature: Some("sig-anthropic".into()),
                    wire: Some(ProviderWire::Anthropic),
                },
                ContentBlock::ToolCall {
                    id: "call-google".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "a.rs" }),
                    thought_signature: Some("tool-sig-google".into()),
                    wire: Some(ProviderWire::Google),
                },
                ContentBlock::ToolCall {
                    id: "call-legacy".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "b.rs" }),
                    thought_signature: Some("tool-sig-legacy".into()),
                    wire: None,
                },
                ContentBlock::ToolCall {
                    id: "call-anthropic".into(),
                    name: "read".into(),
                    arguments: json!({ "path": "c.rs" }),
                    thought_signature: Some("tool-sig-anthropic".into()),
                    wire: Some(ProviderWire::Anthropic),
                },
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
        body["contents"][0]["parts"],
        json!([
            { "text": "google thought", "thought": true, "thoughtSignature": "sig-google" },
            { "text": "legacy thought", "thought": true, "thoughtSignature": "sig-legacy" },
            { "text": "anthropic thought", "thought": true },
            {
                "thoughtSignature": "tool-sig-google",
                "functionCall": { "id": "call-google", "name": "read", "args": { "path": "a.rs" } }
            },
            {
                "thoughtSignature": "tool-sig-legacy",
                "functionCall": { "id": "call-legacy", "name": "read", "args": { "path": "b.rs" } }
            },
            {
                "functionCall": { "id": "call-anthropic", "name": "read", "args": { "path": "c.rs" } }
            }
        ])
    );
}
