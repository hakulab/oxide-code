use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::{TempDir, tempdir};

use super::super::{Agent, AgentConfig, AgentEvent};
use super::{empty_agent, seeded_session_store};
use crate::client::{ClientError, ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{CompactionTrigger, SUMMARY_OPEN_TAG, parse_compaction_summary};
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest, RpcError};
use crate::session::SessionStore;
use crate::test_support::{ScriptedPlugin, ScriptedReply, ScriptedWire, test_manifest};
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
            compaction: true,
            ..test_manifest("bad-compactor")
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
    let parsed = parse_compaction_summary(&latest.summary).expect("parse persisted summary");
    assert_eq!(parsed.summary, "## Goal\nFallback summary");
    assert_eq!(
        parsed.archived_session_id.as_deref(),
        Some("session-compact")
    );
    assert_eq!(parsed.archived_seq_range, Some((0, 1)));
    assert_eq!(
        parse_compaction_summary(&outcome.summary),
        Some(parsed),
        "in-memory outcome summary should match persisted summary"
    );
}

#[tokio::test]
async fn auto_compact_respects_threshold_and_enabled_flag() {
    let cases = [
        (
            "triggers above threshold and refreshes system",
            true,
            80,
            true,
            vec![
                high_usage_write_turn("out.txt"),
                text_turn("## Goal\nAuto summary"),
                text_turn("All done."),
            ],
            "write out.txt",
            true,
            3,
            Some("fresh-sys"),
        ),
        (
            "disabled skips compaction above threshold",
            false,
            80,
            false,
            vec![
                high_usage_write_turn("disabled.txt"),
                text_turn("All done."),
            ],
            "write disabled.txt",
            false,
            2,
            None,
        ),
        (
            "zero pct triggers immediately",
            true,
            0,
            false,
            vec![
                text_turn("## Goal\nZero pct summary"),
                text_turn("All done."),
            ],
            "next turn",
            true,
            2,
            None,
        ),
    ];

    for (
        label,
        enabled,
        pct,
        refresh_system,
        turns,
        prompt,
        expect_compacted,
        expect_requests,
        expect_last_system,
    ) in cases
    {
        let dir = tempdir().expect("create tempdir");
        let wire = scripted_wire(turns);
        let mut agent = Agent::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext::new(dir.path()),
            auto_compact_config(enabled, pct),
        );
        if refresh_system {
            agent = agent.with_system_refresher(Arc::new(|| Some("fresh-sys".into())));
        }

        let events: Vec<AgentEvent> = agent
            .run(vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user(prompt),
            ])
            .collect()
            .await;

        let compacted = events.iter().any(|ev| {
            matches!(
                ev,
                AgentEvent::Compacted {
                    trigger: CompactionTrigger::Auto,
                    ..
                }
            )
        });
        assert_eq!(compacted, expect_compacted, "case `{label}`");

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), expect_requests, "case `{label}`");
        if let Some(expected_sys) = expect_last_system {
            assert_eq!(
                requests.last().and_then(|r| r.system.as_deref()),
                Some(expected_sys),
                "case `{label}`"
            );
        }
    }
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

    let initial_active = store
        .lock()
        .unwrap()
        .load_active_messages("session-post-compact")
        .unwrap();
    assert_eq!(initial_active.len(), 3);

    let agent = empty_agent(dir.path())
        .with_session(Arc::clone(&store), "session-post-compact")
        .with_history(initial_active);

    (dir, store, agent)
}
