use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tempfile::tempdir;

use super::super::{
    AgentConfig, AgentEvent, AgentStopReason, CancellationToken, RunOptions, SteeringMessage,
    SteeringMode, SteeringSender, steering_channel,
};
use super::{GatedStreamWire, stub_file_tools_registry};
use crate::attachments::attachment_from_bytes;
use crate::client::{ResponseEvent, StopReason, Usage, Wire};
use crate::hooks::{HookErrorPolicy, HookEvent, HookInput, HookRunner};
use crate::message::{AttachmentSource, ContentBlock, Message, Role};
use crate::plugin::{PluginHookSubscription, PluginManager, PluginManifest};
use crate::session::SessionStore;
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, SessionSeed, TEST_MODEL,
    command_hook, events_turn, mock_hook_command, test_manifest, text_turn, tool_call_turn,
};
use crate::tools::{ToolContext, ToolRegistry};

#[tokio::test]
async fn steering_injects_at_tool_boundary_and_persists_to_session() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-1")
        .title("Steering")
        .into_shared_store();

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_1",
            "write",
            json!({ "path": "note.txt", "content": "hi" }),
        ),
        text_turn("Steered reply."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_session(Arc::clone(&store), "session-1");

    let (tx, rx) = steering_channel();
    assert!(!tx.is_closed());
    tx.send("   ", SteeringMode::Queue)
        .expect("queue blank steering");
    tx.send("Also check formatting.", SteeringMode::Queue)
        .expect("queue steering message");

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Write note.txt")],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            mode: SteeringMode::Queue,
            ..
        } if message == &Message::user("Also check formatting.")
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
    assert_eq!(persisted.len(), 4);
    assert_eq!(persisted[0].message, Message::user("Write note.txt"));
    assert_eq!(
        persisted[3].message,
        Message::user("Also check formatting.")
    );
}

#[tokio::test]
async fn steering_pre_completion_cases() {
    let cases = [
        PreCompletionCase {
            label: "injects before completion when turns remain",
            max_turns: None,
            replies: &["First answer.", "Follow-up answer."],
            queued: &["Refine the answer."],
            expect_injected: Some("Refine the answer."),
            expect_turns: 2,
        },
        PreCompletionCase {
            label: "whitespace-only steering is ignored without extra turn",
            max_turns: None,
            replies: &["Done."],
            queued: &["   ", "\n\t"],
            expect_injected: None,
            expect_turns: 1,
        },
        PreCompletionCase {
            label: "not injected when max_turns reached",
            max_turns: Some(1),
            replies: &["Final."],
            queued: &["Follow up after limit"],
            expect_injected: None,
            expect_turns: 1,
        },
    ];

    for case in cases {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::from_turns(
            case.replies.iter().map(|text| text_turn(*text)),
        ));

        let mut builder =
            AgentTestBuilder::new(dir.path()).wire(Arc::clone(&wire) as Arc<dyn Wire>);
        if let Some(limit) = case.max_turns {
            builder = builder.max_turns(limit);
        }
        let agent = builder.build();

        let (tx, rx) = steering_channel();
        for msg in case.queued {
            tx.send(*msg, SteeringMode::Queue)
                .expect("queue steering message");
        }

        let events: Vec<AgentEvent> = agent
            .run(
                vec![Message::user("Initial prompt")],
                RunOptions::default().with_steering(rx),
            )
            .collect()
            .await;

        let label = case.label;
        match case.expect_injected {
            Some(expected) => assert!(
                events.iter().any(|event| matches!(
                    event,
                    AgentEvent::SteeringInjected {
                        message,
                        mode: SteeringMode::Queue,
                        ..
                    } if message == &Message::user(expected)
                )),
                "case `{label}` expected SteeringInjected(`{expected}`)"
            ),

            None => assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::SteeringInjected { .. })),
                "case `{label}` must not inject steering"
            ),
        }
        assert_eq!(
            wire.recorded_requests().len(),
            case.expect_turns,
            "case `{label}`"
        );
        assert!(
            matches!(
                events.last(),
                Some(AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns,
                    ..
                }) if *turns == case.expect_turns
            ),
            "case `{label}` expected Done with {} turns",
            case.expect_turns
        );
    }
}

#[tokio::test]
async fn steering_not_injected_at_tool_boundary_when_max_turns_reached() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-1")
        .title("Max turns")
        .into_shared_store();

    let wire = Arc::new(ScriptedWire::from_turns([tool_call_turn(
        "call_1",
        "write",
        json!({ "path": "note.txt", "content": "hi" }),
    )]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(stub_file_tools_registry())
        .max_turns(1)
        .build()
        .with_session(Arc::clone(&store), "session-1");

    let (tx, rx) = steering_channel();
    tx.send("Should not be injected on max turns", SteeringMode::Queue)
        .expect("queue steering");

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Write note.txt")],
            RunOptions::default().with_steering(rx),
        )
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

#[tokio::test]
async fn steering_persistence_error_aborts_at_tool_boundary_and_pre_completion() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));

    let tool_wire = Arc::new(ScriptedWire::from_turns([tool_call_turn(
        "call_1",
        "write",
        json!({ "path": "note.txt", "content": "hi" }),
    )]));
    let tool_agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&tool_wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_session(Arc::clone(&store), "missing-session");

    let (tx, rx) = steering_channel();
    tx.send("persist at tool boundary", SteeringMode::Queue)
        .expect("queue steering");
    let tool_events: Vec<AgentEvent> = tool_agent
        .run(
            vec![Message::user("Write note.txt")],
            RunOptions::default().with_steering(rx),
        )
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

    let completion_wire = Arc::new(ScriptedWire::from_turns([text_turn("First answer.")]));
    let completion_agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&completion_wire) as Arc<dyn Wire>)
        .build()
        .with_session(store, "missing-session");

    let (tx, rx) = steering_channel();
    tx.send("persist before completion", SteeringMode::Queue)
        .expect("queue steering");
    let completion_events: Vec<AgentEvent> = completion_agent
        .run(
            vec![Message::user("Hello")],
            RunOptions::default().with_steering(rx),
        )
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

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build();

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
        .run(
            vec![Message::user("Original prompt")],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TextDelta(text) if text == "Redirected answer."
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            mode: SteeringMode::Interrupt,
            ..
        } if message == &Message::user("Switch direction.")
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
                    wire: None,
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

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build();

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
        .run(
            vec![Message::user("Write never.txt")],
            RunOptions::default().with_steering(rx),
        )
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

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "blocking_tool".into(),
                arguments: json!({}),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::ToolCall {
                id: "call_2".into(),
                name: "blocking_tool".into(),
                arguments: json!({}),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("Recovered after interrupt."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire)
        .tools(tools)
        .session_mode(super::super::SessionMode::Yolo)
        .build();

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
        .run(
            vec![Message::user("Run blocking tools")],
            RunOptions::default().with_steering(rx),
        )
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
            message,
            mode: SteeringMode::Interrupt,
            ..
        } if message == &Message::user("Abort tools and summarize.")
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
async fn run_with_steering_and_cancel_redirects_on_interrupt_then_aborts_on_cancel() {
    let dir = tempdir().expect("create tempdir");
    let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
    let tool_started = Arc::new(tokio::sync::Notify::new());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(BlockingTool {
        started: Arc::clone(&tool_started),
    }));

    let wire = Arc::new(GatedStreamWire::new(
        vec![
            vec![ResponseEvent::TextDelta("Initial ".into())],
            vec![
                ResponseEvent::ToolCall {
                    id: "call_1".into(),
                    name: "blocking_tool".into(),
                    arguments: json!({}),
                    thought_signature: None,
                    wire: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ],
        ],
        true,
        Arc::clone(&first_chunk_sent),
    ));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .session_mode(super::super::SessionMode::Yolo)
        .build();

    let (tx, rx) = steering_channel();
    let cancel = CancellationToken::new();
    let tx_clone = tx.clone();
    let cancel_clone = cancel.clone();
    let chunk_notify = Arc::clone(&first_chunk_sent);
    let tool_notify = Arc::clone(&tool_started);
    tokio::spawn(async move {
        chunk_notify.notified().await;
        tx_clone
            .send("Redirect to tool.", SteeringMode::Interrupt)
            .expect("send steering interrupt");
        tool_notify.notified().await;
        cancel_clone.cancel();
    });

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Original prompt")],
            RunOptions::default().with_steering(rx).with_cancel(cancel),
        )
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            mode: SteeringMode::Interrupt,
            ..
        } if message == &Message::user("Redirect to tool.")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolCallStart { id, .. } if id == "call_1"
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Done { .. })),
        "external cancellation must abort without emitting Done"
    );
    assert_eq!(wire.recorded_requests().len(), 2);
}

#[tokio::test]
async fn run_with_steering_and_cancel_returns_immediately_when_pre_cancelled() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn(
        "should never be requested",
    )]));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build();

    let (_tx, rx) = steering_channel();
    let cancel = CancellationToken::new();
    cancel.cancel();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("hello")],
            RunOptions::default().with_steering(rx).with_cancel(cancel),
        )
        .collect()
        .await;

    assert_eq!(events, []);
    assert_eq!(wire.recorded_requests().len(), 0);
}

#[test]
fn steering_sender_pop_last_and_drain_are_atomic() {
    let (tx, mut rx) = steering_channel();
    assert!(tx.is_empty());
    assert_eq!(tx.len(), 0);
    assert_eq!(tx.snapshot(), Vec::new());

    tx.send("first", SteeringMode::Queue)
        .expect("queue first steering");
    tx.send("second", SteeringMode::Queue)
        .expect("queue second steering");
    assert!(!tx.is_empty());
    assert_eq!(tx.len(), 2);
    assert_eq!(
        tx.snapshot(),
        vec![
            SteeringMessage::text("first"),
            SteeringMessage::text("second"),
        ]
    );

    // LIFO recall removes only the last queued item.
    assert_eq!(
        tx.pop_last(),
        Some((SteeringMessage::text("second"), SteeringMode::Queue))
    );
    assert_eq!(tx.len(), 1);
    assert_eq!(tx.snapshot(), vec![SteeringMessage::text("first")]);

    // Draining atomically empties the queue so a subsequent pop_last sees None.
    let drained = rx.drain_and_reset();
    assert_eq!(
        drained,
        vec![(SteeringMessage::text("first"), SteeringMode::Queue)]
    );
    assert!(tx.is_empty());
    assert_eq!(tx.pop_last(), None);
}

#[test]
fn pop_last_user_skips_peer_mail_and_preserves_fifo_order() {
    let (tx, mut rx) = steering_channel();
    tx.send(SteeringMessage::text("user-1"), SteeringMode::Queue)
        .expect("queue user-1");
    tx.send(SteeringMessage::peer_mail("peer-1"), SteeringMode::Queue)
        .expect("queue peer-1");
    tx.send(SteeringMessage::text("user-2"), SteeringMode::Interrupt)
        .expect("queue user-2");
    tx.send(SteeringMessage::peer_mail("peer-2"), SteeringMode::Queue)
        .expect("queue peer-2");

    assert_eq!(
        tx.pop_last_user(),
        Some((SteeringMessage::text("user-2"), SteeringMode::Interrupt))
    );
    assert_eq!(
        tx.pop_last_user(),
        Some((SteeringMessage::text("user-1"), SteeringMode::Queue))
    );
    assert_eq!(tx.pop_last_user(), None);

    let remaining = rx.drain_and_reset();
    assert_eq!(
        remaining,
        vec![
            (SteeringMessage::peer_mail("peer-1"), SteeringMode::Queue),
            (SteeringMessage::peer_mail("peer-2"), SteeringMode::Queue),
        ]
    );
}

#[test]
fn promote_user_interrupt_upgrades_user_entries_in_fifo_order_and_skips_peer_mail() {
    let (tx, mut rx) = steering_channel();
    assert!(!tx.promote_user_interrupt());
    assert!(!rx.active_token().is_cancelled());

    tx.send(SteeringMessage::peer_mail("peer-only"), SteeringMode::Queue)
        .expect("queue peer-only");
    assert!(!tx.promote_user_interrupt());
    assert!(!rx.active_token().is_cancelled());

    tx.send(SteeringMessage::text("user-1"), SteeringMode::Queue)
        .expect("queue user-1");
    tx.send(SteeringMessage::peer_mail("peer-2"), SteeringMode::Queue)
        .expect("queue peer-2");
    tx.send(SteeringMessage::text("user-2"), SteeringMode::Queue)
        .expect("queue user-2");

    assert!(tx.promote_user_interrupt());
    assert!(rx.active_token().is_cancelled());

    let drained = rx.drain_and_reset();
    assert_eq!(
        drained,
        vec![
            (SteeringMessage::peer_mail("peer-only"), SteeringMode::Queue),
            (SteeringMessage::text("user-1"), SteeringMode::Interrupt),
            (SteeringMessage::peer_mail("peer-2"), SteeringMode::Queue),
            (SteeringMessage::text("user-2"), SteeringMode::Interrupt),
        ]
    );

    tx.send(SteeringMessage::text("user-3"), SteeringMode::Queue)
        .expect("queue user-3");
    let token = rx.active_token();
    drop(rx);
    assert!(!tx.promote_user_interrupt());
    assert!(!token.is_cancelled());
}

#[tokio::test]
async fn promote_user_interrupt_cancels_in_flight_stream_and_runs_follow_up_turn() {
    let dir = tempdir().expect("create tempdir");
    let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
    let wire = Arc::new(GatedStreamWire::new(
        vec![
            vec![ResponseEvent::ReasoningDelta {
                text: "Thinking...".into(),
                signature: None,
                wire: None,
            }],
            vec![
                ResponseEvent::TextDelta("Promoted follow-up reply.".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ],
        true,
        Arc::clone(&first_chunk_sent),
    ));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build();

    let (tx, rx) = steering_channel();
    let tx_clone = tx.clone();
    let notify_clone = Arc::clone(&first_chunk_sent);
    tokio::spawn(async move {
        notify_clone.notified().await;
        tx_clone
            .send("Flush queued steering now.", SteeringMode::Queue)
            .expect("queue steering");
        assert!(tx_clone.promote_user_interrupt());
    });

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Original prompt")],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            mode: SteeringMode::Interrupt,
            ..
        } if message == &Message::user("Flush queued steering now.")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TextDelta(text) if text == "Promoted follow-up reply."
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
        requests[1].messages.last(),
        Some(&Message::user("Flush queued steering now."))
    );
}

#[test]
fn steering_message_preserves_display_metadata_into_message() {
    let raw = vec![ContentBlock::Text {
        text: "run $review".into(),
        citations: Vec::new(),
    }];
    let steering = SteeringMessage::text("<skill name=\"review\">body</skill>\n\nrun $review")
        .with_context_tags(vec!["review".into()])
        .with_display(crate::message::MessageDisplay::UserPrompt {
            content: raw.clone(),
        });

    assert_eq!(steering.display_content(), raw.as_slice());
    let cloned_msg = steering.clone().into_message();
    assert_eq!(cloned_msg.display_content(), raw.as_slice());
    assert_eq!(cloned_msg.context_tags, vec!["review"]);

    let consumed_msg = steering.clone().into_message();
    assert_eq!(consumed_msg, cloned_msg);
    assert_eq!(steering.into_display_content(), raw);
}

#[test]
fn steering_channel_close_semantics() {
    // Dropping receiver marks sender closed and returns Err with the payload.
    let (tx, rx) = steering_channel();
    drop(rx);
    assert!(tx.is_closed());
    assert_eq!(
        tx.send("after drop", SteeringMode::Queue),
        Err(SteeringMessage::text("after drop"))
    );
}

#[test]
fn steering_message_blocks_preserves_interleaved_order_and_empty_checks() {
    let attachment = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("diagram.png".into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };

    let interleaved = SteeringMessage::blocks(vec![
        ContentBlock::Text {
            text: String::new(),
            citations: Vec::new(),
        },
        ContentBlock::Text {
            text: "Compare ".into(),
            citations: Vec::new(),
        },
        attachment.clone(),
        ContentBlock::Text {
            text: " with the trace.".into(),
            citations: Vec::new(),
        },
    ]);

    let expected_message = Message::new(
        Role::User,
        vec![
            ContentBlock::Text {
                text: "Compare ".into(),
                citations: Vec::new(),
            },
            attachment.clone(),
            ContentBlock::Text {
                text: " with the trace.".into(),
                citations: Vec::new(),
            },
        ],
    );

    assert!(!interleaved.is_empty());
    assert_eq!(interleaved.message.content, expected_message.content);
    assert_eq!(interleaved.clone().into_message(), expected_message);
    assert_eq!(interleaved.into_message(), expected_message);

    assert!(SteeringMessage::blocks(Vec::new()).is_empty());
    assert!(
        SteeringMessage::blocks(vec![
            ContentBlock::Text {
                text: "  \n\t ".into(),
                citations: Vec::new(),
            },
            ContentBlock::Text {
                text: String::new(),
                citations: Vec::new(),
            },
        ])
        .is_empty()
    );
    assert!(
        !SteeringMessage::blocks(vec![
            ContentBlock::Text {
                text: "   ".into(),
                citations: Vec::new()
            },
            attachment
        ])
        .is_empty()
    );
}

#[tokio::test]
async fn steering_with_attachments_persists_blobs_and_delivers_wire_message() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-att")
        .title("Attachments")
        .into_shared_store();

    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png";
    let attachment = attachment_from_bytes(png_bytes, "image/png", Some("shot.png".into()), 1024)
        .expect("encode png attachment");

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("First answer."),
        text_turn("Saw image."),
    ]));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_session(Arc::clone(&store), "session-att");

    let (tx, rx) = steering_channel();
    let steering_msg = SteeringMessage::blocks(vec![
        ContentBlock::Text {
            text: "Compare ".into(),
            citations: Vec::new(),
        },
        attachment.clone(),
        ContentBlock::Text {
            text: " with the logs.".into(),
            citations: Vec::new(),
        },
    ]);
    assert!(!steering_msg.is_empty());
    tx.send(steering_msg, SteeringMode::Queue)
        .expect("queue attachment steering");

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Start")],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    let expected_msg = Message::new(
        Role::User,
        vec![
            ContentBlock::Text {
                text: "Compare ".into(),
                citations: Vec::new(),
            },
            attachment,
            ContentBlock::Text {
                text: " with the logs.".into(),
                citations: Vec::new(),
            },
        ],
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            mode: SteeringMode::Queue,
            ..
        } if message == &expected_msg
    )));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.last(), Some(&expected_msg));

    let guard = store.lock().expect("lock store");
    let persisted = guard
        .load_messages("session-att")
        .expect("load persisted messages");
    assert_eq!(persisted.len(), 3);
    assert_eq!(persisted[0].message, Message::user("Start"));
    assert_eq!(persisted[1].message, Message::assistant("First answer."));
    assert_eq!(persisted[2].message.role, Role::User);
    assert!(matches!(
        persisted[2].message.content.as_slice(),
        [
            ContentBlock::Text { text: before, .. },
            ContentBlock::Attachment {
                media_type,
                filename,
                source: AttachmentSource::BlobRef { size_bytes, .. },
            },
            ContentBlock::Text { text: after, .. },
        ] if before == "Compare "
            && media_type == "image/png"
            && filename.as_deref() == Some("shot.png")
            && *size_bytes == png_bytes.len() as u64
            && after == " with the logs."
    ));
    let hydrated = guard
        .hydrate_message(&persisted[2].message)
        .expect("hydrate persisted steering message");
    assert_eq!(hydrated, expected_msg);
}

#[tokio::test]
async fn queued_steering_does_not_interrupt_in_flight_tool_call() {
    let dir = tempdir().expect("create tempdir");
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GatedTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("call_1", "gated_tool", json!({})),
        text_turn("Completed after queued steering."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .session_mode(super::super::SessionMode::Yolo)
        .build();

    let (tx, rx) = steering_channel();
    let tx_clone = tx.clone();
    let started_clone = Arc::clone(&started);
    let release_clone = Arc::clone(&release);
    tokio::spawn(async move {
        started_clone.notified().await;
        tx_clone
            .send("Queue after tool finishes.", SteeringMode::Queue)
            .expect("queue steering while tool runs");
        tokio::task::yield_now().await;
        release_clone.notify_one();
    });

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Run gated tool")],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolResult {
            call_id,
            content,
            is_error: false,
            ..
        } if call_id == "call_1" && content == "gated ok"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            mode: SteeringMode::Queue,
            ..
        } if message == &Message::user("Queue after tool finishes.")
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
async fn steering_interrupt_during_auto_compaction_injects_without_burning_turn_or_turn_end() {
    let dir = tempdir().expect("create tempdir");
    let turn_end_log = dir.path().join("turn-end.log");
    let turn_end_log_path = turn_end_log.to_string_lossy();
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::TurnEnd,
        None,
        mock_hook_command(&["log", &turn_end_log_path, "turn"]),
    )]);

    let (tx, rx) = steering_channel();
    let plugins = interrupting_compactor_plugin(tx.clone()).await;

    let wire = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "call_1".into(),
                name: "write".into(),
                arguments: json!({ "path": "a.txt", "content": "hi" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Usage(Usage {
                input_tokens: 9_000,
                output_tokens: 100,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("Handled after interrupt."),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.max_turns = Some(2);
    cfg.context_window = Some(10_000);
    cfg.compaction.enabled = true;
    cfg.compaction.auto_compact_pct = 80;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_hooks(hooks)
        .with_plugins(plugins);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier"),
                Message::assistant("reply"),
                Message::user("write a.txt"),
            ],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::SteeringInjected { message, mode: SteeringMode::Interrupt, .. }
            if message == &Message::user("Interrupt during compaction")
    )));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 2,
            ..
        })
    ));

    assert_eq!(
        events
            .iter()
            .filter(|ev| matches!(ev, AgentEvent::Compacting { .. }))
            .count(),
        1,
        "interrupted auto-compaction must not retry or re-enter compaction"
    );
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::CompactionFailed { .. })),
        "interrupted auto-compaction must not emit CompactionFailed"
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages.last(),
        Some(&Message::user("Interrupt during compaction"))
    );
    assert_eq!(
        std::fs::read_to_string(&turn_end_log)
            .expect("read turn_end log")
            .lines()
            .count(),
        2,
    );
}

#[tokio::test]
async fn non_compacted_run_with_persisted_steering_does_not_duplicate_on_append_turn_messages() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-steer-no-compact")
        .title("SteerNoCompact")
        .messages([Message::user("Write note.txt")])
        .into_shared_store();

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_1",
            "write",
            json!({ "path": "note.txt", "content": "hi" }),
        ),
        text_turn("Steered final answer."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_session(Arc::clone(&store), "session-steer-no-compact");

    let (tx, rx) = steering_channel();
    tx.send("Follow-up steering.", SteeringMode::Queue)
        .expect("queue steering");

    let initial_messages = store
        .lock()
        .expect("lock store")
        .load_active_messages("session-steer-no-compact")
        .expect("load initial messages");
    let prior_count = initial_messages.len();

    let events: Vec<AgentEvent> = agent
        .run(initial_messages, RunOptions::default().with_steering(rx))
        .collect()
        .await;

    let final_messages = match events.last() {
        Some(AgentEvent::Done { messages, .. }) => messages.clone(),
        other => panic!("expected Done event, got {other:?}"),
    };

    let guard = store.lock().expect("lock store");
    guard
        .append_turn_messages(
            "session-steer-no-compact",
            &final_messages,
            prior_count,
            false,
        )
        .expect("append turn messages");

    let reloaded = guard
        .load_active_messages("session-steer-no-compact")
        .expect("reload active messages");
    assert_eq!(reloaded, final_messages);
}

#[tokio::test]
async fn steering_persistence_detects_concurrent_session_write_atomically() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-steer-conflict")
        .title("SteerConflict")
        .messages([Message::user("Write note.txt")])
        .into_shared_store();

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_1",
            "write",
            json!({ "path": "note.txt", "content": "hi" }),
        ),
        text_turn("Should not run after conflict."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_session(Arc::clone(&store), "session-steer-conflict");

    let initial_messages = store
        .lock()
        .expect("lock store")
        .load_active_messages("session-steer-conflict")
        .expect("load initial messages");

    // Simulate a concurrent writer appending a divergent message after this run loaded its
    // initial prefix.
    store
        .lock()
        .expect("lock store")
        .append_message("session-steer-conflict", &Message::user("concurrent write"))
        .expect("append concurrent message");

    let (tx, rx) = steering_channel();
    tx.send("Follow-up steering.", SteeringMode::Queue)
        .expect("queue steering");

    let events: Vec<AgentEvent> = agent
        .run(initial_messages, RunOptions::default().with_steering(rx))
        .collect()
        .await;

    let err_msg = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error(msg) => Some(msg.as_str()),
            _ => None,
        })
        .expect("concurrent write must emit AgentEvent::Error");
    assert!(
        err_msg.contains("concurrent") || err_msg.contains("modified"),
        "expected concurrent write error, got: {err_msg}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::SteeringInjected { .. })),
        "steering must not be injected after atomic persistence fails"
    );

    // Store still contains only the initial prompt plus the concurrent writer's message (no
    // partially persisted tool turn or steering message).
    let reloaded = store
        .lock()
        .expect("lock store")
        .load_active_messages("session-steer-conflict")
        .expect("reload active messages");
    assert_eq!(
        reloaded,
        vec![
            Message::user("Write note.txt"),
            Message::user("concurrent write"),
        ]
    );
}

async fn interrupting_compactor_plugin(tx: SteeringSender) -> Arc<PluginManager> {
    let compactor = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("slow-compactor")
        })
        .on_request("compaction/compact", move |_| {
            tx.send("Interrupt during compaction", SteeringMode::Interrupt)
                .expect("send interrupt during compaction");
            ScriptedReply::Hang
        })
        .connect()
        .await
        .expect("connect slow compactor"),
    );
    Arc::new(PluginManager::from_clients(vec![compactor]))
}

#[tokio::test]
async fn user_steering_blocked_by_user_prompt_submit_hook_is_not_injected_or_persisted() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-1")
        .title("Blocked steering")
        .into_shared_store();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_1",
            "write",
            json!({ "path": "note.txt", "content": "hi" }),
        ),
        text_turn("Done."),
    ]));
    let hooks = user_prompt_submit_hook_runner("prompt-guard", |input| {
        if input
            .prompt
            .as_deref()
            .is_some_and(|p| p.contains("secret"))
        {
            json!({ "block": true, "reason": "secret prompts are disallowed" })
        } else {
            json!({})
        }
    })
    .await;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_hooks(hooks)
        .with_session(Arc::clone(&store), "session-1");

    let (tx, rx) = steering_channel();
    tx.send("secret steer", SteeringMode::Queue)
        .expect("queue blocked user steering");
    tx.send(
        SteeringMessage::peer_mail("secret peer update"),
        SteeringMode::Queue,
    )
    .expect("queue peer mail steering");

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Write note.txt")],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringRejected { reason } if reason == "secret prompts are disallowed"
    )));
    assert!(!events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected { message, .. } if message == &Message::user("secret steer")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            origin: super::super::SteeringOrigin::PeerMail,
            ..
        } if message == &Message::user("secret peer update")
    )));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[1]
            .messages
            .contains(&Message::user("secret steer"))
    );
    assert_eq!(
        requests[1].messages.last(),
        Some(&Message::user("secret peer update"))
    );

    let persisted = store
        .lock()
        .expect("lock store")
        .load_messages("session-1")
        .expect("load persisted messages");
    assert!(
        !persisted
            .iter()
            .any(|row| row.message == Message::user("secret steer"))
    );
    assert!(
        persisted
            .iter()
            .any(|row| row.message == Message::user("secret peer update"))
    );
}

#[tokio::test]
async fn user_steering_allowed_by_user_prompt_submit_hook_applies_injected_context() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-1")
        .title("Allowed steering context")
        .into_shared_store();
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "call_1",
            "write",
            json!({ "path": "note.txt", "content": "hi" }),
        ),
        text_turn("Steered with context."),
    ]));
    let hooks = user_prompt_submit_hook_runner("prompt-context", |input| {
        if input.prompt.as_deref() == Some("Also check formatting.") {
            json!({ "hookSpecificOutput": { "additionalContext": "steer-hook-context" } })
        } else {
            json!({})
        }
    })
    .await;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_hooks(hooks)
        .with_session(Arc::clone(&store), "session-1");

    let (tx, rx) = steering_channel();
    tx.send("Also check formatting.", SteeringMode::Queue)
        .expect("queue user steering");

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Write note.txt")],
            RunOptions::default().with_steering(rx),
        )
        .collect()
        .await;

    let expected_message = Message::new(
        Role::User,
        vec![
            ContentBlock::Text {
                text: "Also check formatting.".into(),
                citations: Vec::new(),
            },
            ContentBlock::Text {
                text: "steer-hook-context".into(),
                citations: Vec::new(),
            },
        ],
    )
    .with_display(crate::message::MessageDisplay::UserPrompt {
        content: vec![ContentBlock::Text {
            text: "Also check formatting.".into(),
            citations: Vec::new(),
        }],
    });
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SteeringInjected {
            message,
            mode: SteeringMode::Queue,
            origin: super::super::SteeringOrigin::User,
        } if message == &expected_message
    )));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.last(), Some(&expected_message));

    let persisted = store
        .lock()
        .expect("lock store")
        .load_messages("session-1")
        .expect("load persisted messages");
    assert_eq!(
        persisted.last().map(|row| &row.message),
        Some(&expected_message)
    );
}

#[tokio::test]
async fn rejected_user_steering_at_pre_completion_and_interrupt_skips_extra_turn() {
    for mode in [SteeringMode::Queue, SteeringMode::Interrupt] {
        let dir = tempdir().expect("create tempdir");
        let store = SessionSeed::new("session-1")
            .title("Rejected steering mode")
            .into_shared_store();
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("Initial answer.")]));
        let hooks = user_prompt_submit_hook_runner("prompt-guard", |input| {
            if input.prompt.as_deref() == Some("blocked follow-up") {
                json!({ "block": true, "reason": "blocked follow-up" })
            } else {
                json!({})
            }
        })
        .await;

        let agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .build()
            .with_hooks(hooks)
            .with_session(Arc::clone(&store), "session-1");

        let (tx, rx) = steering_channel();
        tx.send("blocked follow-up", mode)
            .expect("queue rejected steering");

        let events: Vec<AgentEvent> = agent
            .run(
                vec![Message::user("Initial prompt")],
                RunOptions::default().with_steering(rx),
            )
            .collect()
            .await;

        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::SteeringRejected { reason } if reason == "blocked follow-up"
            )),
            "mode {mode:?} must emit SteeringRejected"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::SteeringInjected { .. })),
            "mode {mode:?} must not inject blocked steering"
        );
        assert_eq!(wire.recorded_requests().len(), 1, "mode {mode:?}");
        assert!(
            matches!(
                events.last(),
                Some(AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    ..
                })
            ),
            "mode {mode:?} must complete cleanly without extra turns"
        );
        assert!(
            store
                .lock()
                .expect("lock store")
                .load_messages("session-1")
                .expect("load persisted messages")
                .is_empty(),
            "mode {mode:?} must not persist blocked steering"
        );
    }
}

async fn user_prompt_submit_hook_runner(
    name: &str,
    handler: impl Fn(HookInput) -> Value + Send + Sync + 'static,
) -> HookRunner {
    let mut manifest = test_manifest(name);
    manifest.hooks = vec![PluginHookSubscription {
        event: HookEvent::UserPromptSubmit,
        matchers: Vec::new(),
        on_error: HookErrorPolicy::Allow,
        stage: None,
    }];
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                let input: HookInput = serde_json::from_value(params).expect("parse HookInput");
                ScriptedReply::Result(handler(input))
            })
            .connect()
            .await
            .expect("connect prompt hook plugin"),
    );
    HookRunner::new(Vec::new()).with_plugins(vec![plugin])
}

struct PreCompletionCase {
    label: &'static str,
    max_turns: Option<usize>,
    replies: &'static [&'static str],
    queued: &'static [&'static str],
    expect_injected: Option<&'static str>,
    expect_turns: usize,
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
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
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

struct GatedTool {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl crate::tools::Tool for GatedTool {
    fn spec(&self) -> crate::message::ToolSpec {
        crate::message::ToolSpec {
            name: "gated_tool".into(),
            description: "Signals start and completes once released.".into(),
            input_schema: json!({ "type": "object", "properties": {} }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(crate::tools::ToolOutput::ok("gated ok"))
    }
}
