use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_util::{Stream, StreamExt as _};
use serde_json::{Map, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::agent::{
    Agent, AgentConfig, AgentEvent, AgentStopReason, DEFAULT_MAX_PAUSE_TURNS, RunOptions,
    SteeringMode, steering_channel,
};
use crate::catalog::ModelCatalog;
use crate::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
use crate::config::{
    ModelConfig, ProviderConfig, ProviderWire, merge_extra_body, merge_server_tools,
};
use crate::message::{ContentBlock, Message, Role};
use crate::subagent::{
    ConfigModelResolver, ModelResolution, ModelResolver as _, ResolvedModelTarget,
};
use crate::test_support::{ScriptedWire, TEST_MODEL};
use crate::tools::{ToolContext, ToolRegistry};

#[tokio::test]
async fn pause_turn_continues_until_end_turn_and_preserves_server_blocks_and_citations() {
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ServerToolUse {
                id: "srv_1".into(),
                name: "web_search".into(),
                input: json!({ "query": "rust" }),
                wire: Some(ProviderWire::Anthropic),
                extra: Map::new(),
            }),
            Ok(ResponseEvent::ServerToolResult {
                tool_use_id: "srv_1".into(),
                content: json!([{ "url": "https://example.test/rust", "title": "Rust" }]),
                is_error: false,
                wire: Some(ProviderWire::Anthropic),
                extra: Map::new(),
            }),
            Ok(ResponseEvent::Done(StopReason::PauseTurn)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Final grounded answer.".into())),
            Ok(ResponseEvent::Citation(json!({
                "type": "web_search_result_location",
                "url": "https://example.test/rust",
                "title": "Rust",
                "encrypted_index": "enc-1",
            }))),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new("."),
        AgentConfig::new(TEST_MODEL),
    );
    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("latest rust")], RunOptions::default())
        .collect()
        .await;

    let Some(AgentEvent::Done {
        reason,
        turns,
        messages,
    }) = events.last()
    else {
        panic!("expected Done event, got {events:?}");
    };
    assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
    assert_eq!(*turns, 2);
    assert_eq!(messages.len(), 3);
    assert!(matches!(
        &messages[1].content[..],
        [
            ContentBlock::ServerToolUse { id, .. },
            ContentBlock::ServerToolResult { tool_use_id, .. }
        ] if id == "srv_1" && tool_use_id == "srv_1"
    ));
    assert!(matches!(
        &messages[2].content[..],
        [ContentBlock::Text { text, citations }]
            if text == "Final grounded answer." && citations.len() == 1
    ));

    // Second request replayed the paused assistant message without injecting a user message.
    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].messages.len(), 2);
    assert_eq!(recorded[1].messages[1].role, Role::Assistant);
}

#[tokio::test]
async fn pause_turn_respects_safety_cap_and_strips_unfinished_server_tool_use() {
    let mut turns = Vec::new();
    for i in 0..=DEFAULT_MAX_PAUSE_TURNS {
        turns.push(Ok(vec![
            Ok(ResponseEvent::ServerToolUse {
                id: format!("srv_{i}"),
                name: "web_search".into(),
                input: json!({ "query": "loop" }),
                wire: Some(ProviderWire::Anthropic),
                extra: Map::new(),
            }),
            Ok(ResponseEvent::Done(StopReason::PauseTurn)),
        ]));
    }
    let wire = Arc::new(ScriptedWire::new(turns));
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new("."),
        AgentConfig::new(TEST_MODEL),
    );
    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("keep pausing")], RunOptions::default())
        .collect()
        .await;

    let Some(AgentEvent::Done {
        reason,
        turns,
        messages,
    }) = events.last()
    else {
        panic!("expected Done event, got {events:?}");
    };
    assert_eq!(*reason, AgentStopReason::Completed(StopReason::PauseTurn));
    assert_eq!(*turns, DEFAULT_MAX_PAUSE_TURNS + 1);
    assert_eq!(
        messages.len(),
        1,
        "empty assistant messages left after stripping unfinished ServerToolUse must be dropped"
    );
    assert_eq!(messages[0].role, Role::User);
}

#[tokio::test]
async fn pause_turn_cross_message_preserves_resolved_server_tool_pair() {
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ServerToolUse {
                id: "srv_split".into(),
                name: "web_search".into(),
                input: json!({ "query": "split turn" }),
                wire: Some(ProviderWire::Anthropic),
                extra: Map::new(),
            }),
            Ok(ResponseEvent::Done(StopReason::PauseTurn)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::ServerToolResult {
                tool_use_id: "srv_split".into(),
                content: json!([{ "url": "https://example.test/split" }]),
                is_error: false,
                wire: Some(ProviderWire::Anthropic),
                extra: Map::new(),
            }),
            Ok(ResponseEvent::TextDelta("Split answer.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new("."),
        AgentConfig::new(TEST_MODEL),
    );
    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("split")], RunOptions::default())
        .collect()
        .await;

    let Some(AgentEvent::Done {
        reason, messages, ..
    }) = events.last()
    else {
        panic!("expected Done event, got {events:?}");
    };
    assert_eq!(*reason, AgentStopReason::Completed(StopReason::EndTurn));
    assert_eq!(messages.len(), 3);
    assert!(matches!(
        &messages[1].content[..],
        [ContentBlock::ServerToolUse { id, .. }] if id == "srv_split"
    ));
    assert!(matches!(
        &messages[2].content[..],
        [
            ContentBlock::ServerToolResult { tool_use_id, .. },
            ContentBlock::Text { text, .. }
        ] if tool_use_id == "srv_split" && text == "Split answer."
    ));

    // Running the trailing-slice sanitizer across the cross-message pair keeps the resolved use.
    let mut sanitized = messages.clone();
    sanitized[2].content.push(ContentBlock::ServerToolUse {
        id: "srv_dangling".into(),
        name: "web_search".into(),
        input: json!({}),
        wire: Some(ProviderWire::Anthropic),
        extra: Map::new(),
    });
    crate::agent::turn::strip_unfinished_server_tool_uses(&mut sanitized);
    assert_eq!(sanitized.len(), 3);
    assert!(matches!(
        &sanitized[1].content[..],
        [ContentBlock::ServerToolUse { id, .. }] if id == "srv_split"
    ));
    assert!(
        !sanitized[2]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ServerToolUse { id, .. } if id == "srv_dangling"))
    );
}

#[tokio::test]
async fn max_tokens_cutoff_strips_unfinished_server_tool_use_and_tool_call() {
    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::ServerToolUse {
            id: "srv_done".into(),
            name: "web_search".into(),
            input: json!({ "query": "completed" }),
            wire: Some(ProviderWire::Anthropic),
            extra: Map::new(),
        }),
        Ok(ResponseEvent::ServerToolResult {
            tool_use_id: "srv_done".into(),
            content: json!([]),
            is_error: false,
            wire: Some(ProviderWire::Anthropic),
            extra: Map::new(),
        }),
        Ok(ResponseEvent::ServerToolUse {
            id: "srv_unfinished".into(),
            name: "web_search".into(),
            input: json!({ "query": "cut off" }),
            wire: Some(ProviderWire::Anthropic),
            extra: Map::new(),
        }),
        Ok(ResponseEvent::ToolCall {
            id: "call_cut".into(),
            name: "read".into(),
            arguments: json!({}),
            thought_signature: None,
            wire: None,
        }),
        Ok(ResponseEvent::TextDelta("Partial text".into())),
        Ok(ResponseEvent::Done(StopReason::MaxTokens)),
    ])]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new("."),
        AgentConfig::new(TEST_MODEL),
    );
    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user("go")], RunOptions::default())
        .collect()
        .await;

    let Some(AgentEvent::Done {
        reason, messages, ..
    }) = events.last()
    else {
        panic!("expected Done event");
    };
    assert_eq!(*reason, AgentStopReason::Completed(StopReason::MaxTokens));
    let assistant = &messages[1].content;
    assert!(
        assistant
            .iter()
            .any(|b| matches!(b, ContentBlock::ServerToolUse { id, .. } if id == "srv_done"))
    );
    assert!(assistant.iter().any(
        |b| matches!(b, ContentBlock::ServerToolResult { tool_use_id, .. } if tool_use_id == "srv_done")
    ));
    assert!(
        !assistant
            .iter()
            .any(|b| matches!(b, ContentBlock::ServerToolUse { id, .. } if id == "srv_unfinished"))
    );
    assert!(
        !assistant
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolCall { .. }))
    );
}

#[tokio::test]
async fn queued_steering_after_deferred_server_call_strips_unfinished_server_tool_use() {
    let (steer_tx, steer_rx) = steering_channel();
    steer_tx
        .send("steer now", SteeringMode::Queue)
        .expect("queue steering");

    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Searching...".into())),
            Ok(ResponseEvent::ServerToolUse {
                id: "srv_deferred".into(),
                name: "web_search".into(),
                input: json!({ "query": "pending" }),
                wire: Some(ProviderWire::Anthropic),
                extra: Map::new(),
            }),
            Ok(ResponseEvent::Done(StopReason::PauseTurn)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Handled steering.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new("."),
        AgentConfig::new(TEST_MODEL),
    );
    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("initial")],
            RunOptions::default().with_steering(steer_rx),
        )
        .collect()
        .await;

    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            ..
        })
    ));

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 2);
    let second_msgs = &recorded[1].messages;
    assert_eq!(second_msgs.len(), 3);
    assert_eq!(second_msgs[1].role, Role::Assistant);
    assert!(
        !second_msgs[1]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ServerToolUse { .. })),
        "unfinished ServerToolUse must be stripped before appending steering user message"
    );
    assert_eq!(second_msgs[2].role, Role::User);
}

#[tokio::test]
async fn interrupt_during_pause_turn_strips_unfinished_server_tool_use() {
    let second_turn_started = Arc::new(Notify::new());
    let wire = Arc::new(PauseThenHangWire {
        turn: Mutex::new(0),
        second_turn_started: Arc::clone(&second_turn_started),
    });
    let cancel = CancellationToken::new();
    let cancelled_sink: Arc<Mutex<Option<Vec<Message>>>> = Arc::new(Mutex::new(None));

    let agent = Agent::new(
        wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new("."),
        AgentConfig::new(TEST_MODEL),
    );
    let mut stream = agent.run(
        vec![Message::user("start")],
        RunOptions::default()
            .with_cancel(cancel.clone())
            .with_cancelled_messages_sink(Arc::clone(&cancelled_sink)),
    );

    let cancel_task = tokio::spawn(async move {
        second_turn_started.notified().await;
        cancel.cancel();
    });

    while stream.next().await.is_some() {}
    cancel_task.await.expect("cancel task");

    let saved = cancelled_sink
        .lock()
        .expect("sink lock")
        .take()
        .expect("cancelled messages saved");
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[1].role, Role::Assistant);
    assert!(
        !saved[1]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ServerToolUse { .. })),
        "unfinished ServerToolUse must be stripped from live transcript on pause_turn interrupt"
    );
}

#[test]
fn provider_to_model_merge_is_deterministic() {
    let provider_tools = vec![
        json!({ "type": "web_search_20250305", "name": "web_search" }),
        json!({ "type": "code_execution_20250522", "name": "code_execution" }),
    ];
    let model_tools = vec![
        json!({ "type": "web_search_20250305", "name": "web_search" }),
        json!({ "type": "web_fetch_20250910", "name": "web_fetch" }),
    ];
    assert_eq!(
        merge_server_tools(&provider_tools, &model_tools),
        vec![
            json!({ "type": "web_search_20250305", "name": "web_search" }),
            json!({ "type": "code_execution_20250522", "name": "code_execution" }),
            json!({ "type": "web_fetch_20250910", "name": "web_fetch" }),
        ]
    );

    let provider_extra = BTreeMap::from([
        ("temperature".into(), json!(0.5)),
        ("nested".into(), json!({ "a": 1, "b": 2 })),
    ]);
    let model_extra = BTreeMap::from([
        ("temperature".into(), json!(0.2)),
        ("nested".into(), json!({ "b": 3, "c": 4 })),
    ]);
    assert_eq!(
        merge_extra_body(&provider_extra, &model_extra),
        BTreeMap::from([
            ("temperature".into(), json!(0.2)),
            ("nested".into(), json!({ "a": 1, "b": 3, "c": 4 })),
        ])
    );
}

#[test]
fn config_model_resolver_merges_server_tools_and_deep_merges_extra_body() {
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::new(Vec::new()));
    let providers = BTreeMap::from([(
        "primary".to_owned(),
        ProviderConfig {
            wire: ProviderWire::Anthropic,
            base_url: None,
            api_key: Some("test-key".into()),
            api_key_file: None,
            auth_plugin: None,
            auth_account: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            wire_hints: crate::config::ProviderWireHints::default(),
            server_tools: vec![json!({ "type": "web_search_20250305", "name": "web_search" })],
            extra_body: BTreeMap::from([
                ("service_tier".into(), json!("standard")),
                ("nested".into(), json!({ "a": 1, "b": 2 })),
            ]),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            proxy_url: None,
            proxy_url_file: None,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        },
    )]);
    let models = BTreeMap::from([(
        "search-model".to_owned(),
        ModelConfig {
            provider: "primary".into(),
            model: TEST_MODEL.into(),
            extends: None,
            pricing: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: vec![
                json!({ "type": "web_search_20250305", "name": "web_search" }),
                json!({ "type": "web_fetch_20250910", "name": "web_fetch" }),
            ],
            extra_body: BTreeMap::from([
                ("service_tier".into(), json!("auto")),
                ("nested".into(), json!({ "b": 20, "c": 3 })),
            ]),
        },
    )]);
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.into(),
        provider: Some("primary".into()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ModelResolution::Inherited,
    };
    let resolver = ConfigModelResolver::new(
        wire,
        Some("primary".into()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        ModelCatalog::default(),
    );

    let target = resolver
        .resolve(None, Some("search-model"), None)
        .expect("resolve model");
    assert_eq!(
        target.server_tools,
        vec![
            json!({ "type": "web_search_20250305", "name": "web_search" }),
            json!({ "type": "web_fetch_20250910", "name": "web_fetch" }),
        ]
    );
    assert_eq!(
        target.extra_body,
        BTreeMap::from([
            ("service_tier".into(), json!("auto")),
            ("nested".into(), json!({ "a": 1, "b": 20, "c": 3 })),
        ])
    );
}

struct PauseThenHangWire {
    turn: Mutex<usize>,
    second_turn_started: Arc<Notify>,
}

struct PendingStream;

impl Stream for PendingStream {
    type Item = Result<ResponseEvent, ClientError>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Pending
    }
}

#[async_trait]
impl Wire for PauseThenHangWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        let mut turn = self.turn.lock().expect("turn lock");
        *turn += 1;
        if *turn == 1 {
            Ok(Box::pin(futures_util::stream::iter(vec![
                Ok(ResponseEvent::TextDelta("Working...".into())),
                Ok(ResponseEvent::ServerToolUse {
                    id: "srv_paused".into(),
                    name: "web_search".into(),
                    input: json!({ "query": "slow" }),
                    wire: Some(ProviderWire::Anthropic),
                    extra: Map::new(),
                }),
                Ok(ResponseEvent::Done(StopReason::PauseTurn)),
            ])))
        } else {
            self.second_turn_started.notify_one();
            Ok(Box::pin(PendingStream))
        }
    }
}
