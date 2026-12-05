use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::{TempDir, tempdir};

use super::super::{Agent, AgentConfig, AgentEvent};
use crate::client::{ClientError, ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{CompactionTrigger, SUMMARY_OPEN_TAG};
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest, RpcError};
use crate::session::SessionStore;
use crate::test_support::{ScriptedPlugin, ScriptedReply, ScriptedWire};
use crate::tools::{ToolContext, ToolRegistry};

#[tokio::test]
async fn manual_compact_persists_refreshes_system_and_falls_back_from_failing_plugin() {
    let dir = tempdir().expect("create tempdir");
    let history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let store = seeded_session_store("session-compact", "Compact", &history, None);
    let wire = scripted_wire(vec![text_turn("## Goal\nFallback summary")]);

    let failing_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            name: "bad-compactor".into(),
            version: "0.1.0".into(),
            tools: Vec::new(),
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: Vec::new(),
            hints: Vec::new(),
            compaction: true,
        })
        .on_request("compaction/compact", |_| {
            ScriptedReply::Error(RpcError::method_not_found("compaction/compact"))
        })
        .connect()
        .await
        .unwrap(),
    );

    let mut cfg = AgentConfig::new("mock-model");
    cfg.compaction.keep_recent_tokens = 0;

    let mut agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        cfg,
    )
    .with_session(Arc::clone(&store), "session-compact")
    .with_plugins(Arc::new(PluginManager::from_clients(vec![failing_plugin])))
    .with_system_refresher(Arc::new(|| Some("refreshed system".into())))
    .with_history(history);

    let outcome = agent
        .compact(CompactionTrigger::Manual, Some("focus on goal"))
        .await
        .expect("manual compact");

    assert_eq!(outcome.before_messages, 3);
    assert_eq!(outcome.after_messages, 2);
    assert!(outcome.summary.contains(SUMMARY_OPEN_TAG));
    assert!(outcome.summary.contains("Fallback summary"));
    assert_eq!(agent.config.system.as_deref(), Some("refreshed system"));

    let latest = store
        .lock()
        .unwrap()
        .latest_compaction("session-compact")
        .unwrap()
        .expect("persisted compaction");
    assert_eq!(latest.up_to_seq, 1);
    assert_eq!(latest.trigger, "manual");
}

#[tokio::test]
async fn auto_compact_triggers_in_run_loop_when_context_fill_reaches_threshold() {
    let dir = tempdir().expect("create tempdir");
    let wire = scripted_wire(vec![
        high_usage_write_turn("out.txt"),
        text_turn("## Goal\nAuto summary"),
        text_turn("All done."),
    ]);
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        auto_compact_config(true, 80),
    )
    .with_system_refresher(Arc::new(|| Some("fresh-sys".into())));

    let events: Vec<AgentEvent> = agent
        .run(vec![
            Message::user("earlier turn"),
            Message::assistant("earlier reply"),
            Message::user("write out.txt"),
        ])
        .collect()
        .await;

    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            ..
        }
    )));
    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].system.as_deref(), Some("fresh-sys"));
}

#[tokio::test]
async fn auto_compact_disabled_skips_compaction_even_above_threshold() {
    let dir = tempdir().expect("create tempdir");
    let wire = scripted_wire(vec![
        high_usage_write_turn("disabled.txt"),
        text_turn("All done."),
    ]);
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        auto_compact_config(false, 80),
    );

    let events: Vec<AgentEvent> = agent
        .run(vec![
            Message::user("earlier turn"),
            Message::assistant("earlier reply"),
            Message::user("write disabled.txt"),
        ])
        .collect()
        .await;

    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Compacted { .. })),
        "disabled compaction must not emit AgentEvent::Compacted"
    );
    assert_eq!(wire.recorded_requests().len(), 2);
}

#[tokio::test]
async fn auto_compact_zero_pct_triggers_immediately() {
    let dir = tempdir().expect("create tempdir");
    let wire = scripted_wire(vec![
        text_turn("## Goal\nZero pct summary"),
        text_turn("All done."),
    ]);
    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        auto_compact_config(true, 0),
    );

    let events: Vec<AgentEvent> = agent
        .run(vec![
            Message::user("earlier turn"),
            Message::assistant("earlier reply"),
            Message::user("next turn"),
        ])
        .collect()
        .await;

    assert!(events.iter().any(|ev| matches!(
        ev,
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            ..
        }
    )));
    assert_eq!(wire.recorded_requests().len(), 2);
}

#[tokio::test]
async fn incremental_compact_with_prefix_len_one_preserves_kept_messages_on_reload() {
    let dir = tempdir().expect("create tempdir");
    let store = seeded_session_store(
        "session-inc",
        "Incremental",
        &[
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
        ],
        Some((
            1,
            indoc! {"
                <compaction-summary>
                First summary
                </compaction-summary>"
            },
        )),
    );
    let wire = scripted_wire(vec![text_turn("Updated summary")]);
    let mut cfg = AgentConfig::new("mock-model");
    cfg.compaction.keep_recent_tokens = 0;

    let initial_active = store
        .lock()
        .unwrap()
        .load_active_messages("session-inc")
        .unwrap();
    assert_eq!(initial_active.len(), 2);

    let mut agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        cfg,
    )
    .with_session(Arc::clone(&store), "session-inc")
    .with_history(initial_active);

    // Active history is [prev_summary, u1], so cut = 1 (compacted_prefix_len == 1).
    let outcome = agent
        .compact(CompactionTrigger::Manual, None)
        .await
        .expect("incremental compact");

    assert_eq!(outcome.compacted_prefix_len, 1);
    let reloaded = store
        .lock()
        .unwrap()
        .load_active_messages("session-inc")
        .unwrap();
    assert_eq!(reloaded.len(), 2);
    assert_eq!(reloaded[1], Message::user("u1"));
}

#[test]
fn post_compaction_fork_and_rewind_before_user_message_reload_history_from_sqlite() {
    let (_dir, store, mut agent) = compacted_session_fixture();

    let fork_id = agent
        .fork_session(Some(1))
        .expect("fork after compaction")
        .expect("fork id");

    let expected_fork = store
        .lock()
        .unwrap()
        .load_active_messages(&fork_id)
        .unwrap();
    assert_eq!(agent.history, expected_fork);
    assert_eq!(
        agent.history,
        vec![
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
        ]
    );

    agent
        .rewind_before_user_message(1)
        .expect("rewind before u1");

    let expected_before = store
        .lock()
        .unwrap()
        .load_active_messages(&fork_id)
        .unwrap();
    assert_eq!(agent.history, expected_before);
    assert_eq!(
        agent.history,
        vec![Message::user("u0"), Message::assistant("a0")]
    );
}

#[test]
fn post_compaction_rewind_to_user_message_invalidates_compaction_and_reloads_from_sqlite() {
    let (_dir, store, mut agent) = compacted_session_fixture();

    agent
        .rewind_to_user_message(0)
        .expect("rewind to u0 after compaction");

    let expected = store
        .lock()
        .unwrap()
        .load_active_messages("session-post-compact")
        .unwrap();
    assert_eq!(agent.history, expected);
    assert_eq!(agent.history, vec![Message::user("u0")]);
}

fn scripted_wire(turns: Vec<Vec<Result<ResponseEvent, ClientError>>>) -> Arc<ScriptedWire> {
    Arc::new(ScriptedWire::new(turns.into_iter().map(Ok).collect()))
}

fn text_turn(text: &str) -> Vec<Result<ResponseEvent, ClientError>> {
    vec![
        Ok(ResponseEvent::TextDelta(text.into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ]
}

fn high_usage_write_turn(path: &str) -> Vec<Result<ResponseEvent, ClientError>> {
    vec![
        Ok(ResponseEvent::ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: json!({ "path": path, "content": "hi\n" }),
            thought_signature: None,
        }),
        Ok(ResponseEvent::Usage(Usage {
            input_tokens: 9_000,
            output_tokens: 500,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })),
        Ok(ResponseEvent::Done(StopReason::ToolUse)),
    ]
}

fn auto_compact_config(enabled: bool, auto_compact_pct: u8) -> AgentConfig {
    let mut cfg = AgentConfig::new("mock-model");
    cfg.context_window = Some(10_000);
    cfg.compaction.enabled = enabled;
    cfg.compaction.auto_compact_pct = auto_compact_pct;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;
    cfg
}

fn seeded_session_store(
    session_id: &str,
    title: &str,
    messages: &[Message],
    compaction: Option<(i64, &str)>,
) -> Arc<Mutex<SessionStore>> {
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session(session_id, title, "mock-model", "/work")
            .unwrap();
        for message in messages {
            guard.append_message(session_id, message).unwrap();
        }
        if let Some((up_to_seq, summary)) = compaction {
            guard
                .record_compaction(session_id, up_to_seq, summary, "manual")
                .unwrap();
        }
    }
    store
}

fn compacted_session_fixture() -> (TempDir, Arc<Mutex<SessionStore>>, Agent) {
    let dir = tempdir().expect("create tempdir");
    let store = seeded_session_store(
        "session-post-compact",
        "PostCompact",
        &[
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
            Message::assistant("a1"),
            Message::user("u2"),
            Message::assistant("a2"),
        ],
        Some((
            3,
            indoc! {"
                <compaction-summary>
                Compacted u0..a1
                </compaction-summary>"
            },
        )),
    );

    let wire = Arc::new(ScriptedWire::new(Vec::new()));
    let initial_active = store
        .lock()
        .unwrap()
        .load_active_messages("session-post-compact")
        .unwrap();
    assert_eq!(initial_active.len(), 3);

    let agent = Agent::new(
        wire as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    )
    .with_session(Arc::clone(&store), "session-post-compact")
    .with_history(initial_active);

    (dir, store, agent)
}
