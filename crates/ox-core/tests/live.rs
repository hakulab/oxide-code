//! Opt-in live integration tests against a real LLM provider endpoint.

use std::fmt::Write as _;
use std::path::PathBuf;

use futures_util::StreamExt as _;
use ox_core::client::anthropic::AnthropicWire;
use ox_core::client::google::GoogleWire;
use ox_core::client::openai::OpenAiWire;
use ox_core::client::{EventStream, Request, ResponseEvent, Usage, Wire};
use ox_core::config::{Config, ProviderWire};
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role, ToolSpec};
use serde_json::json;

/// Base64-encoded 1x1 transparent PNG image.
const TINY_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";

#[tokio::test]
#[ignore = "requires live provider config (OX_LIVE_CONFIG)"]
async fn live_text_completion() {
    let target = load_live_target();
    let req = Request {
        model: target.model,
        system: None,
        messages: vec![Message::user("Reply with exactly: pong")],
        tools: Vec::new(),
        max_output_tokens: Some(512),
        reasoning_effort: None,
    };

    let stream = target.wire.stream(req).await.expect("stream should open");
    let text = collect_text_response(stream, "stream").await;

    assert!(
        text.to_lowercase().contains("pong"),
        "expected reply containing `pong`, got: {text:?}"
    );
}

#[tokio::test]
#[ignore = "requires live provider config (OX_LIVE_CONFIG)"]
async fn live_tool_call_roundtrip() {
    let target = load_live_target();
    let tool = ToolSpec {
        name: "get_weather".to_owned(),
        description: "Returns the current weather for a city.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "city": { "type": "string" }
            },
            "required": ["city"]
        }),
        deferred: false,
        display_arg: None,
    };

    let turn1 = Request {
        model: target.model.clone(),
        system: Some("Always use the get_weather tool when asked about weather.".to_owned()),
        messages: vec![Message::user("What is the weather in Tokyo?")],
        tools: vec![tool.clone()],
        max_output_tokens: Some(512),
        reasoning_effort: None,
    };

    let mut stream = target.wire.stream(turn1).await.expect("turn 1 should open");
    let mut assistant_blocks = Vec::new();
    let mut tool_call_id = None;

    while let Some(event) = stream.next().await {
        push_coalesced_event(
            &mut assistant_blocks,
            &mut tool_call_id,
            event.expect("turn 1 event should succeed"),
        );
    }

    let call_id = tool_call_id.expect("model should emit a get_weather tool call");
    let turn2 = Request {
        model: target.model,
        system: Some("Always use the get_weather tool when asked about weather.".to_owned()),
        messages: vec![
            Message::user("What is the weather in Tokyo?"),
            Message {
                role: Role::Assistant,
                content: assistant_blocks,
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    call_id,
                    content: "Sunny, 22C".to_owned(),
                    is_error: false,
                }],
            },
        ],
        tools: vec![tool],
        max_output_tokens: Some(512),
        reasoning_effort: None,
    };

    let stream = target.wire.stream(turn2).await.expect("turn 2 should open");
    let final_text = collect_text_response(stream, "turn 2").await;

    let lower = final_text.to_lowercase();
    assert!(
        lower.contains("22") || lower.contains("sunny"),
        "expected final reply referencing tool output, got: {final_text:?}"
    );
}

#[tokio::test]
#[ignore = "requires live provider config (OX_LIVE_CONFIG)"]
async fn live_multimodal_image_attachment() {
    let target = load_live_target();
    let req = Request {
        model: target.model,
        system: None,
        messages: vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "Confirm you received this image in one short sentence.".to_owned(),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".to_owned(),
                    filename: Some("pixel.png".to_owned()),
                    source: AttachmentSource::Base64 {
                        data: TINY_PNG_BASE64.to_owned(),
                    },
                },
            ],
        }],
        tools: Vec::new(),
        max_output_tokens: Some(256),
        reasoning_effort: None,
    };

    let stream = target.wire.stream(req).await.expect("stream should open");
    let text = collect_text_response(stream, "stream").await;

    assert!(
        !text.trim().is_empty(),
        "expected non-empty reply for image attachment"
    );
}

#[tokio::test]
#[ignore = "requires live provider config (OX_LIVE_CONFIG)"]
async fn live_streaming_cancellation() {
    let target = load_live_target();
    let req = Request {
        model: target.model,
        system: None,
        messages: vec![Message::user(
            "Count slowly from 1 to 100, writing each number on its own line.",
        )],
        tools: Vec::new(),
        max_output_tokens: Some(1024),
        reasoning_effort: None,
    };

    let mut stream = target.wire.stream(req).await.expect("stream should open");
    let mut saw_delta = false;

    while let Some(event) = stream.next().await {
        match event.expect("stream event should succeed") {
            ResponseEvent::TextDelta(_) | ResponseEvent::ReasoningDelta { .. } => {
                saw_delta = true;
                break;
            }
            ResponseEvent::Done(_) => break,
            ResponseEvent::RedactedReasoning(_)
            | ResponseEvent::ToolCall { .. }
            | ResponseEvent::Usage(_) => {}
        }
    }

    assert!(
        saw_delta,
        "expected at least one streaming delta before cancel"
    );
    drop(stream);
}

#[tokio::test]
#[ignore = "requires live provider config (OX_LIVE_CONFIG)"]
async fn live_usage_and_prompt_cache() {
    let target = load_live_target();
    let system_prompt = build_cacheable_system_prompt();

    let turn1 = Request {
        model: target.model.clone(),
        system: Some(system_prompt.clone()),
        messages: vec![Message::user("Reply with exactly: one")],
        tools: Vec::new(),
        max_output_tokens: Some(128),
        reasoning_effort: None,
    };
    let stream1 = target.wire.stream(turn1).await.expect("turn 1 should open");
    let (reply1, usage1) = collect_response_with_usage(stream1, "turn 1").await;

    assert!(
        usage1.input_tokens > 0 && usage1.output_tokens > 0,
        "expected positive input and output tokens on turn 1, got {usage1:?}"
    );
    println!(
        "turn 1 usage: input={} output={} cache_read={} cache_write={}",
        usage1.input_tokens,
        usage1.output_tokens,
        usage1.cache_read_tokens,
        usage1.cache_write_tokens
    );

    let turn2 = Request {
        model: target.model,
        system: Some(system_prompt),
        messages: vec![
            Message::user("Reply with exactly: one"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: reply1 }],
            },
            Message::user("Reply with exactly: two"),
        ],
        tools: Vec::new(),
        max_output_tokens: Some(128),
        reasoning_effort: None,
    };
    let stream2 = target.wire.stream(turn2).await.expect("turn 2 should open");
    let (_reply2, usage2) = collect_response_with_usage(stream2, "turn 2").await;

    assert!(
        usage2.input_tokens > 0 && usage2.output_tokens > 0,
        "expected positive input and output tokens on turn 2, got {usage2:?}"
    );
    println!(
        "turn 2 usage: input={} output={} cache_read={} cache_write={}",
        usage2.input_tokens,
        usage2.output_tokens,
        usage2.cache_read_tokens,
        usage2.cache_write_tokens
    );
}

struct LiveTarget {
    wire: Box<dyn Wire>,
    model: String,
}

fn load_live_target() -> LiveTarget {
    let config_path = std::env::var_os("OX_LIVE_CONFIG")
        .map(PathBuf::from)
        .expect("set OX_LIVE_CONFIG to a TOML configuration file path");
    let raw = std::fs::read_to_string(&config_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", config_path.display()));
    let config: Config = toml::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", config_path.display()));

    let model_key = std::env::var("OX_LIVE_MODEL")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| config.default_model.clone())
        .expect("set OX_LIVE_MODEL or default_model in OX_LIVE_CONFIG");

    let model_cfg = config
        .models
        .get(&model_key)
        .unwrap_or_else(|| panic!("model `{model_key}` not found in config"));
    let provider_cfg = config
        .providers
        .get(&model_cfg.provider)
        .unwrap_or_else(|| panic!("provider `{}` not found in config", model_cfg.provider));

    let wire: Box<dyn Wire> = match provider_cfg.wire {
        ProviderWire::Anthropic => Box::new(
            AnthropicWire::new(provider_cfg.clone())
                .unwrap_or_else(|err| panic!("failed to build AnthropicWire: {err}")),
        ),
        ProviderWire::Google => Box::new(
            GoogleWire::new(provider_cfg.clone())
                .unwrap_or_else(|err| panic!("failed to build GoogleWire: {err}")),
        ),
        ProviderWire::OpenAi => Box::new(
            OpenAiWire::new(provider_cfg.clone())
                .unwrap_or_else(|err| panic!("failed to build OpenAiWire: {err}")),
        ),
    };

    LiveTarget {
        wire,
        model: model_cfg.model.clone(),
    }
}

fn build_cacheable_system_prompt() -> String {
    let mut prompt = String::from(
        "You are a concise assistant participating in a prompt-cache and token-usage smoke test. \
         Follow user instructions exactly.\n\nReference handbook:\n",
    );
    for idx in 1..=70 {
        _ = writeln!(
            prompt,
            "Section {idx:02}: When handling workspace automation, keep state deterministic, \
             validate inputs before mutating files, and report concise outcomes without extraneous \
             commentary or formatting."
        );
    }
    prompt
}

async fn collect_text_response(stream: EventStream, label: &str) -> String {
    collect_response_with_usage(stream, label).await.0
}

async fn collect_response_with_usage(mut stream: EventStream, label: &str) -> (String, Usage) {
    let mut text = String::new();
    let mut usage = Usage::default();
    let mut done = false;

    while let Some(event) = stream.next().await {
        match event.unwrap_or_else(|err| panic!("{label} event should succeed: {err}")) {
            ResponseEvent::TextDelta(chunk) => text.push_str(&chunk),
            ResponseEvent::Usage(u) => usage += u,
            ResponseEvent::Done(_) => done = true,
            ResponseEvent::ReasoningDelta { .. }
            | ResponseEvent::RedactedReasoning(_)
            | ResponseEvent::ToolCall { .. } => {}
        }
    }

    assert!(done, "{label} should emit Done");
    (text, usage)
}

fn push_coalesced_event(
    assistant_blocks: &mut Vec<ContentBlock>,
    tool_call_id: &mut Option<String>,
    event: ResponseEvent,
) {
    match event {
        ResponseEvent::ReasoningDelta { text, signature } => {
            if let Some(ContentBlock::Reasoning {
                text: existing_text,
                signature: existing_sig,
            }) = assistant_blocks.last_mut()
            {
                existing_text.push_str(&text);
                if signature.is_some() {
                    *existing_sig = signature;
                }
            } else {
                assistant_blocks.push(ContentBlock::Reasoning { text, signature });
            }
        }

        ResponseEvent::RedactedReasoning(data) => {
            assistant_blocks.push(ContentBlock::RedactedReasoning { data });
        }

        ResponseEvent::TextDelta(text) => {
            if let Some(ContentBlock::Text {
                text: existing_text,
            }) = assistant_blocks.last_mut()
            {
                existing_text.push_str(&text);
            } else {
                assistant_blocks.push(ContentBlock::Text { text });
            }
        }

        ResponseEvent::ToolCall {
            id,
            name,
            arguments,
            thought_signature,
        } => {
            assert_eq!(name, "get_weather");
            *tool_call_id = Some(id.clone());
            assistant_blocks.push(ContentBlock::ToolCall {
                id,
                name,
                arguments,
                thought_signature,
            });
        }

        ResponseEvent::Usage(_) | ResponseEvent::Done(_) => {}
    }
}
