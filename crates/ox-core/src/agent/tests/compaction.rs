use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::tempdir;

use super::super::{Agent, AgentConfig, AgentEvent};
use crate::client::{ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{CompactionTrigger, SUMMARY_OPEN_TAG};
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest, RpcError};
use crate::session::SessionStore;
use crate::test_support::{ScriptedPlugin, ScriptedReply, ScriptedWire};
use crate::tools::{ToolContext, ToolRegistry};

#[tokio::test]
async fn manual_compact_persists_refreshes_system_and_falls_back_from_failing_plugin() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("session-compact", "Compact", "mock-model", "/work")
            .unwrap();
        guard
            .append_message("session-compact", &Message::user("first"))
            .unwrap();
        guard
            .append_message("session-compact", &Message::assistant("reply"))
            .unwrap();
        guard
            .append_message("session-compact", &Message::user("second"))
            .unwrap();
    }

    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("## Goal\nFallback summary".into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));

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
    .with_history(vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ]);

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
    let wire = Arc::new(ScriptedWire::new(vec![
        // Turn 1: tool call + high usage exceeding threshold triggers auto-compact before turn 2.
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "c1".into(),
                name: "write".into(),
                arguments: json!({ "path": "out.txt", "content": "hi\n" }),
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
        ]),
        // Compaction call: returns summary.
        Ok(vec![
            Ok(ResponseEvent::TextDelta("## Goal\nAuto summary".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
        // Turn 2: final answer.
        Ok(vec![
            Ok(ResponseEvent::TextDelta("All done.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let mut cfg = AgentConfig::new("mock-model");
    cfg.context_window = Some(10_000);
    cfg.compaction.auto_compact_pct = 80;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;

    let agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        cfg,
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
async fn auto_compact_disabled_skips_compaction_and_zero_pct_triggers_on_any_usage() {
    let dir = tempdir().expect("create tempdir");

    // compaction.enabled = false skips auto-compaction even when context fill exceeds threshold.
    let disabled_wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::ToolCall {
                id: "c1".into(),
                name: "write".into(),
                arguments: json!({ "path": "disabled.txt", "content": "hi\n" }),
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
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("All done.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let mut disabled_cfg = AgentConfig::new("mock-model");
    disabled_cfg.context_window = Some(10_000);
    disabled_cfg.compaction.enabled = false;
    disabled_cfg.compaction.auto_compact_pct = 80;
    disabled_cfg.compaction.reserve_tokens = 1_000;
    disabled_cfg.compaction.keep_recent_tokens = 0;

    let disabled_agent = Agent::new(
        Arc::clone(&disabled_wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        disabled_cfg,
    );
    let disabled_events: Vec<AgentEvent> = disabled_agent
        .run(vec![
            Message::user("earlier turn"),
            Message::assistant("earlier reply"),
            Message::user("write disabled.txt"),
        ])
        .collect()
        .await;

    assert!(
        !disabled_events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Compacted { .. })),
        "disabled compaction must not emit AgentEvent::Compacted"
    );
    assert_eq!(disabled_wire.recorded_requests().len(), 2);

    // auto_compact_pct = 0 sets effective_threshold to 0, so compaction triggers immediately before
    // turn 1 (even when last_context_fill is 0).
    let zero_pct_wire = Arc::new(ScriptedWire::new(vec![
        Ok(vec![
            Ok(ResponseEvent::TextDelta("## Goal\nZero pct summary".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
        Ok(vec![
            Ok(ResponseEvent::TextDelta("All done.".into())),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ]),
    ]));

    let mut zero_pct_cfg = AgentConfig::new("mock-model");
    zero_pct_cfg.context_window = Some(10_000);
    zero_pct_cfg.compaction.enabled = true;
    zero_pct_cfg.compaction.auto_compact_pct = 0;
    zero_pct_cfg.compaction.keep_recent_tokens = 0;

    let zero_pct_agent = Agent::new(
        Arc::clone(&zero_pct_wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::with_defaults()),
        ToolContext::new(dir.path()),
        zero_pct_cfg,
    );
    let zero_pct_events: Vec<AgentEvent> = zero_pct_agent
        .run(vec![
            Message::user("earlier turn"),
            Message::assistant("earlier reply"),
            Message::user("next turn"),
        ])
        .collect()
        .await;

    assert!(zero_pct_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            ..
        }
    )));
    assert_eq!(zero_pct_wire.recorded_requests().len(), 2);
}

#[tokio::test]
async fn incremental_compact_with_prefix_len_one_preserves_kept_messages_on_reload() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("session-inc", "Incremental", "mock-model", "/work")
            .unwrap();
        guard
            .append_message("session-inc", &Message::user("u0"))
            .unwrap();
        guard
            .append_message("session-inc", &Message::assistant("a0"))
            .unwrap();
        guard
            .append_message("session-inc", &Message::user("u1"))
            .unwrap();
        guard
            .record_compaction(
                "session-inc",
                1,
                indoc! {"
                    <compaction-summary>
                    First summary
                    </compaction-summary>
                "}
                .trim_end(),
                "manual",
            )
            .unwrap();
    }

    let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
        Ok(ResponseEvent::TextDelta("Updated summary".into())),
        Ok(ResponseEvent::Done(StopReason::EndTurn)),
    ])]));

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
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end test covering compaction, rewind, and fork"
)]
fn post_compaction_rewind_and_fork_reload_history_from_sqlite() {
    let dir = tempdir().expect("create tempdir");
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    let messages = [
        Message::user("u0"),
        Message::assistant("a0"),
        Message::user("u1"),
        Message::assistant("a1"),
        Message::user("u2"),
        Message::assistant("a2"),
    ];
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("session-post-compact", "PostCompact", "mock-model", "/work")
            .unwrap();
        for message in &messages {
            guard
                .append_message("session-post-compact", message)
                .unwrap();
        }
        guard
            .record_compaction(
                "session-post-compact",
                3,
                indoc! {"
                    <compaction-summary>
                    Compacted u0..a1
                    </compaction-summary>
                "}
                .trim_end(),
                "manual",
            )
            .unwrap();
    }

    let wire = Arc::new(ScriptedWire::new(Vec::new()));
    let initial_active = store
        .lock()
        .unwrap()
        .load_active_messages("session-post-compact")
        .unwrap();
    assert_eq!(initial_active.len(), 3);

    let mut agent = Agent::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    )
    .with_session(Arc::clone(&store), "session-post-compact")
    .with_history(initial_active);

    // Fork at user turn 1 (u1), which predates the compaction boundary.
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

    // Rewind the forked session before user turn 1 -> leaves [u0, a0].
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

    // Rewind the original compacted session to user turn 0 (u0), invalidating the compaction.
    let orig_active = store
        .lock()
        .unwrap()
        .load_active_messages("session-post-compact")
        .unwrap();
    let mut orig_agent = Agent::new(
        wire as Arc<dyn Wire>,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(dir.path()),
        AgentConfig::new("mock-model"),
    )
    .with_session(Arc::clone(&store), "session-post-compact")
    .with_history(orig_active);

    orig_agent
        .rewind_to_user_message(0)
        .expect("rewind to u0 after compaction");
    let expected_orig = store
        .lock()
        .unwrap()
        .load_active_messages("session-post-compact")
        .unwrap();
    assert_eq!(orig_agent.history, expected_orig);
    assert_eq!(orig_agent.history, vec![Message::user("u0")]);
}
