use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::{TempDir, tempdir};

use super::super::{Agent, AgentConfig, AgentEvent, RunOptions};
use super::{empty_agent, stub_file_tools_registry};
use crate::client::{ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{
    CompactionError, CompactionTrigger, SUMMARY_OPEN_TAG, parse_compaction_summary,
};
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest, RpcError};
use crate::session::{RewindTarget, SessionStore};
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedTurn, ScriptedWire, SessionSeed,
    TEST_MODEL, events_turn, test_manifest, text_turn,
};

#[tokio::test]
async fn manual_compact_persists_refreshes_system_and_dispatches_to_plugin() {
    let dir = tempdir().expect("create tempdir");
    let history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let store = SessionSeed::new("session-compact")
        .title("Compact")
        .messages(history.clone())
        .into_shared_store();
    let plugins = compactor_plugin_manager("## Goal\nPlugin summary").await;

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.keep_recent_tokens = 0;

    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_session(Arc::clone(&store), "session-compact")
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(|| Some("refreshed system".into())))
        .with_history(history);

    let outcome = agent
        .compact(CompactionTrigger::Manual, Some("focus on goal"))
        .await
        .expect("manual compact");

    assert_eq!(outcome.before_messages, 3);
    assert_eq!(outcome.after_messages, 2);
    assert!(outcome.summary.contains(SUMMARY_OPEN_TAG));
    assert!(outcome.summary.contains("Plugin summary"));
    assert_eq!(agent.config.system.as_deref(), Some("refreshed system"));

    let latest = store
        .lock()
        .expect("lock store")
        .latest_compaction("session-compact")
        .expect("load latest compaction")
        .expect("persisted compaction");
    assert_eq!(latest.up_to_seq, 1);
    assert_eq!(latest.trigger, "manual");
    let parsed = parse_compaction_summary(&latest.summary).expect("parse persisted summary");
    assert_eq!(parsed.summary, "## Goal\nPlugin summary");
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
async fn manual_compact_reports_unavailable_plugin_rpc_and_empty_summary_errors() {
    let dir = tempdir().expect("create tempdir");
    let history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.keep_recent_tokens = 0;

    let mut no_plugin_agent = AgentTestBuilder::new(dir.path())
        .config(cfg.clone())
        .build()
        .with_history(history.clone());
    assert!(matches!(
        no_plugin_agent
            .compact(CompactionTrigger::Manual, None)
            .await,
        Err(CompactionError::Unavailable)
    ));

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
        .expect("connect failing compactor"),
    );
    let mut err_agent = AgentTestBuilder::new(dir.path())
        .config(cfg.clone())
        .build()
        .with_plugins(Arc::new(PluginManager::from_clients(vec![failing_plugin])))
        .with_history(history.clone());
    assert!(matches!(
        err_agent.compact(CompactionTrigger::Manual, None).await,
        Err(CompactionError::Plugin(_))
    ));

    let mut empty_agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_plugins(compactor_plugin_manager("   \n  ").await)
        .with_history(history);
    assert!(matches!(
        empty_agent.compact(CompactionTrigger::Manual, None).await,
        Err(CompactionError::EmptySummary)
    ));
}

#[tokio::test]
async fn auto_compact_respects_threshold_and_enabled_flag() {
    let cases = [
        (
            "triggers above threshold and refreshes system",
            true,
            80,
            true,
            vec![high_usage_write_turn("out.txt"), text_turn("All done.")],
            "write out.txt",
            true,
            2,
            Some("fresh-sys"),
            "## Goal\nAuto summary",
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
            "## Goal\nUnused summary",
        ),
        (
            "zero pct triggers immediately",
            true,
            0,
            false,
            vec![text_turn("All done.")],
            "next turn",
            true,
            1,
            None,
            "## Goal\nZero pct summary",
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
        plugin_summary,
    ) in cases
    {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::from_turns(turns));
        let plugins = compactor_plugin_manager(plugin_summary).await;
        let mut agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .tools(stub_file_tools_registry())
            .config(auto_compact_config(enabled, pct))
            .build()
            .with_plugins(plugins);
        if refresh_system {
            agent = agent.with_system_refresher(Arc::new(|| Some("fresh-sys".into())));
        }

        let events: Vec<AgentEvent> = agent
            .run(
                vec![
                    Message::user("earlier turn"),
                    Message::assistant("earlier reply"),
                    Message::user(prompt),
                ],
                RunOptions::default(),
            )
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
async fn auto_compact_without_plugin_continues_without_failing_turn() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("All done.")]));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .config(auto_compact_config(true, 0))
        .build();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("next turn"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Compacted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );
    assert_eq!(wire.recorded_requests().len(), 1);
}

#[tokio::test]
async fn incremental_compact_with_prefix_len_one_preserves_kept_messages_on_reload() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-inc")
        .title("Incremental")
        .messages([
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
        ])
        .compaction(
            1,
            indoc! {"
                <compaction-summary>
                First summary
                </compaction-summary>"
            },
            "manual",
        )
        .into_shared_store();
    let plugins = compactor_plugin_manager("Updated summary").await;
    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.keep_recent_tokens = 0;

    let initial_active = store
        .lock()
        .expect("lock store")
        .load_active_messages("session-inc")
        .expect("load active messages");
    assert_eq!(initial_active.len(), 2);

    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_session(Arc::clone(&store), "session-inc")
        .with_plugins(plugins)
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
        .rewind(RewindTarget::BeforeUserTurn(1))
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
        .rewind(RewindTarget::AfterUserTurn(0))
        .expect("rewind to u0 after compaction");

    let expected = store
        .lock()
        .unwrap()
        .load_active_messages("session-post-compact")
        .unwrap();
    assert_eq!(agent.history, expected);
    assert_eq!(agent.history, vec![Message::user("u0")]);
}

async fn compactor_plugin_manager(summary: &'static str) -> Arc<PluginManager> {
    let plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("compactor")
        })
        .on_request("compaction/compact", move |_| {
            ScriptedReply::Result(json!({ "summary": summary }))
        })
        .connect()
        .await
        .expect("connect compactor plugin"),
    );
    Arc::new(PluginManager::from_clients(vec![plugin]))
}

fn high_usage_write_turn(path: &str) -> ScriptedTurn {
    events_turn([
        ResponseEvent::ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: json!({ "path": path, "content": "hi\n" }),
            thought_signature: None,
        },
        ResponseEvent::Usage(Usage {
            input_tokens: 9_000,
            output_tokens: 500,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Done(StopReason::ToolUse),
    ])
}

fn auto_compact_config(enabled: bool, auto_compact_pct: u8) -> AgentConfig {
    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.context_window = Some(10_000);
    cfg.compaction.enabled = enabled;
    cfg.compaction.auto_compact_pct = auto_compact_pct;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;
    cfg
}

fn compacted_session_fixture() -> (TempDir, Arc<Mutex<SessionStore>>, Agent) {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-post-compact")
        .title("PostCompact")
        .messages([
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
            Message::assistant("a1"),
            Message::user("u2"),
            Message::assistant("a2"),
        ])
        .compaction(
            3,
            indoc! {"
                <compaction-summary>
                Compacted u0..a1
                </compaction-summary>"
            },
            "manual",
        )
        .into_shared_store();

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
