use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tempfile::tempdir;

use super::super::{
    Agent, AgentConfig, AgentEvent, AgentStopReason, SteeringMode, steering_channel,
};
use super::GatedStreamWire;
use crate::client::{ResponseEvent, StopReason, Wire};
use crate::message::Message;
use crate::session::SessionStore;
use crate::test_support::ScriptedWire;
use crate::tools::{ToolContext, ToolRegistry};

#[tokio::test]
async fn steering_injects_at_tool_boundary_and_persists_to_session() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("session-1", "Steering", "claude-sonnet-5-5", "/work")
        .expect("create session");

    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "write".into(),
                arguments: json!({ "path": "note.txt", "content": "hi" }),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Steered reply.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_session(Arc::clone(&store), "session-1");

    let (tx, rx) = steering_channel();
    assert!(!tx.is_closed());
    tx.send("   ", SteeringMode::Queue)
        .expect("queue blank steering");
    tx.send("Also check formatting.", SteeringMode::Queue)
        .expect("queue steering message");

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Write note.txt")], rx)
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            content,
            mode: SteeringMode::Queue,
        } if content == "Also check formatting."
    )));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages.last(),
        Some(&Message::user("Also check formatting."))
    );

    let persisted = store
        .lock()
        .expect("lock store")
        .load_messages("session-1")
        .expect("load persisted messages");
    assert_eq!(persisted.len(), 1);
    assert_eq!(
        persisted[0].message,
        Message::user("Also check formatting.")
    );
}

#[tokio::test]
async fn steering_injects_before_completion_when_turns_remain() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::TextDelta("First answer.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("Follow-up answer.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    );

    let (tx, rx) = steering_channel();
    tx.send("Refine the answer.", SteeringMode::Queue)
        .expect("queue pre-completion steering");

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Initial prompt")], rx)
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            content,
            mode: SteeringMode::Queue,
        } if content == "Refine the answer."
    )));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        })
    ));
}

#[tokio::test]
async fn steering_whitespace_only_is_ignored_without_extra_turn() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("Done.".into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    );

    let (tx, rx) = steering_channel();
    tx.send("   ", SteeringMode::Queue).expect("queue spaces");
    tx.send("\n\t", SteeringMode::Queue)
        .expect("queue newline and tab");

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Hello")], rx)
        .collect()
        .await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
    );
    assert_eq!(wire.recorded_requests().len(), 1);
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            ..
        })
    ));
}

#[tokio::test]
async fn steering_not_injected_pre_completion_when_max_turns_reached() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("Final.".into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));

    let mut config = AgentConfig::new("claude-sonnet-5-5");
    config.max_turns = 1;

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        config,
    );

    let (tx, rx) = steering_channel();
    tx.send("Follow up after limit", SteeringMode::Queue)
        .expect("queue steering");

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Hello")], rx)
        .collect()
        .await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
    );
    assert_eq!(wire.recorded_requests().len(), 1);
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            ..
        })
    ));
}

#[tokio::test]
async fn steering_persistence_error_aborts_at_tool_boundary_and_pre_completion() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));

    let tool_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::ToolCall {
            id: "call_1".into(),
            name: "write".into(),
            arguments: json!({ "path": "note.txt", "content": "hi" }),
            thought_signature: None,
        }),
        Ok(ResponseEvent::Done(StopReason::ToolUse)),
    ])]));
    let tool_agent = Agent::new(
        Arc::clone(&tool_wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_session(Arc::clone(&store), "missing-session");

    let (tx, rx) = steering_channel();
    tx.send("persist at tool boundary", SteeringMode::Queue)
        .expect("queue steering");
    let tool_events: Vec<AgentEvent> = tool_agent
        .run_with_steering(vec![Message::user("Write note.txt")], rx)
        .collect()
        .await;

    assert!(tool_events.iter().any(|event| matches!(
        event,
        AgentEvent::Error(msg) if msg.contains("missing-session")
    )));
    assert!(
        !tool_events
            .iter()
            .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
    );
    assert!(
        !tool_events
            .iter()
            .any(|event| matches!(event, AgentEvent::Done { .. }))
    );
    assert_eq!(tool_wire.recorded_requests().len(), 1);

    let completion_wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("First answer.".into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));
    let completion_agent = Agent::new(
        Arc::clone(&completion_wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    )
    .with_session(store, "missing-session");

    let (tx, rx) = steering_channel();
    tx.send("persist before completion", SteeringMode::Queue)
        .expect("queue steering");
    let completion_events: Vec<AgentEvent> = completion_agent
        .run_with_steering(vec![Message::user("Hello")], rx)
        .collect()
        .await;

    assert!(completion_events.iter().any(|event| matches!(
        event,
        AgentEvent::Error(msg) if msg.contains("missing-session")
    )));
    assert!(
        !completion_events
            .iter()
            .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
    );
    assert!(
        !completion_events
            .iter()
            .any(|event| matches!(event, AgentEvent::Done { .. }))
    );
    assert_eq!(completion_wire.recorded_requests().len(), 1);
}

#[tokio::test]
async fn steering_not_injected_at_tool_boundary_when_max_turns_reached() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("session-1", "Max turns", "claude-sonnet-5-5", "/work")
        .expect("create session");

    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::ToolCall {
            id: "call_1".into(),
            name: "write".into(),
            arguments: json!({ "path": "note.txt", "content": "hi" }),
            thought_signature: None,
        }),
        Ok(ResponseEvent::Done(StopReason::ToolUse)),
    ])]));

    let mut config = AgentConfig::new("claude-sonnet-5-5");
    config.max_turns = 1;

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        config,
    )
    .with_session(Arc::clone(&store), "session-1");

    let (tx, rx) = steering_channel();
    tx.send("Should not be injected on max turns", SteeringMode::Queue)
        .expect("queue steering");

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Write note.txt")], rx)
        .collect()
        .await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::SteeringInjected { .. }))
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 1,
            ..
        })
    ));
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .load_messages("session-1")
            .expect("load messages"),
        Vec::new()
    );
}

struct BlockingTool {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl crate::tools::Tool for BlockingTool {
    fn spec(&self) -> crate::message::ToolSpec {
        crate::message::ToolSpec {
            name: "blocking_tool".into(),
            description: "Blocks until cancelled.".into(),
            input_schema: json!({ "type": "object", "properties": {} }),
            deferred: false,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        self.started.notify_one();
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn interrupt_cancels_in_flight_stream_preserves_partial_text_and_starts_next_turn() {
    let dir = tempdir().expect("create tempdir");
    let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
    let wire = Arc::new(GatedStreamWire::new(
        vec![
            vec![ResponseEvent::TextDelta("Partial ".into())],
            vec![
                ResponseEvent::TextDelta("Redirected answer.".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ],
        true,
        Arc::clone(&first_chunk_sent),
    ));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    );

    let (tx, rx) = steering_channel();
    let tx_clone = tx.clone();
    let notify_clone = Arc::clone(&first_chunk_sent);
    tokio::spawn(async move {
        notify_clone.notified().await;
        tx_clone
            .send("Switch direction.", SteeringMode::Interrupt)
            .expect("send interrupt");
    });

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Original prompt")], rx)
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TextDelta(text) if text == "Redirected answer."
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            content,
            mode: SteeringMode::Interrupt,
        } if content == "Switch direction."
    )));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        })
    ));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages,
        vec![
            Message::user("Original prompt"),
            Message::assistant("Partial "),
            Message::user("Switch direction."),
        ]
    );
}

#[tokio::test]
async fn interrupt_during_stream_strips_unexecuted_tool_calls() {
    let dir = tempdir().expect("create tempdir");
    let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
    let wire = Arc::new(GatedStreamWire::new(
        vec![
            vec![
                ResponseEvent::TextDelta("Let me check.".into()),
                ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "write".into(),
                    arguments: json!({ "path": "never.txt", "content": "nope" }),
                    thought_signature: None,
                },
            ],
            vec![
                ResponseEvent::TextDelta("Stopped before tool.".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ],
        true,
        Arc::clone(&first_chunk_sent),
    ));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    );

    let (tx, rx) = steering_channel();
    let tx_clone = tx.clone();
    let notify_clone = Arc::clone(&first_chunk_sent);
    tokio::spawn(async move {
        notify_clone.notified().await;
        tx_clone
            .send("Do not write the file.", SteeringMode::Interrupt)
            .expect("send interrupt");
    });

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Write never.txt")], rx)
        .collect()
        .await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolCallStart { .. }))
    );
    assert!(!dir.path().join("never.txt").exists());

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages,
        vec![
            Message::user("Write never.txt"),
            Message::assistant("Let me check."),
            Message::user("Do not write the file."),
        ]
    );
}

#[tokio::test]
async fn interrupt_during_tool_execution_emits_cancelled_tool_results_and_injects_steering() {
    let dir = tempdir().expect("create tempdir");
    let started = Arc::new(tokio::sync::Notify::new());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BlockingTool {
        started: Arc::clone(&started),
    }));

    let wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "blocking_tool".into(),
                arguments: json!({}),
                thought_signature: None,
            }),
            Ok(ResponseEvent::ToolCall {
                id: "call_2".into(),
                name: "blocking_tool".into(),
                arguments: json!({}),
                thought_signature: None,
            }),
            Ok(ResponseEvent::Done(StopReason::ToolUse)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta(
                "Recovered after interrupt.".into(),
            )),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(tools),
        ToolContext::new(dir.path()),
        AgentConfig::new("claude-sonnet-5-5"),
    );

    let (tx, rx) = steering_channel();
    let tx_clone = tx.clone();
    let started_clone = Arc::clone(&started);
    tokio::spawn(async move {
        started_clone.notified().await;
        tx_clone
            .send("Abort tools and summarize.", SteeringMode::Interrupt)
            .expect("send interrupt");
    });

    let events: Vec<AgentEvent> = agent
        .run_with_steering(vec![Message::user("Run blocking tools")], rx)
        .collect()
        .await;

    let tool_results: Vec<(&str, &str, bool)> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } => Some((call_id.as_str(), content.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_results,
        vec![
            ("call_1", "Cancelled by user interrupt", true),
            ("call_2", "Cancelled by user interrupt", true),
        ]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            content,
            mode: SteeringMode::Interrupt,
        } if content == "Abort tools and summarize."
    )));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        })
    ));
}
