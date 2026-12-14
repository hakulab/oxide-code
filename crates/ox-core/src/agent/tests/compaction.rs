use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::Notify;

use super::super::compaction::AutoCompactionGuard;
use super::super::{
    AgentConfig, AgentEvent, CancellationToken, CompactionConfirmContext, CompactionConfirmHandler,
    DEFAULT_AUTO_COMPACT_COOLDOWN_TURNS, RunOptions,
};
use super::stub_file_tools_registry;
use crate::client::{ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{
    CompactionError, CompactionTrigger, SUMMARY_OPEN_TAG, parse_compaction_summary,
};
use crate::config::CompactionMode;
use crate::hooks::{HookConfig, HookEvent, HookRunner};
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest, RpcError};
use crate::session::{ForkPoint, RewindTarget, SessionStore};
use crate::skills::SkillRegistry;
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedTurn, ScriptedWire, SessionSeed,
    TEST_MODEL, events_turn, test_manifest, text_turn,
};

#[tokio::test]
async fn manual_compact_persists_refreshes_system_and_dispatches_to_plugin() {
    let dir = tempdir().expect("create tempdir");
    let mut history = vec![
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
        .with_system_refresher(Arc::new(|| Some("refreshed system".into())));

    let outcome = agent
        .compact(
            &mut history,
            CompactionTrigger::Manual,
            Some("focus on goal"),
        )
        .await
        .expect("manual compact");

    assert_eq!(history.len(), 2);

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
        .build();
    let mut no_plugin_history = history.clone();
    assert!(matches!(
        no_plugin_agent
            .compact(&mut no_plugin_history, CompactionTrigger::Manual, None)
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
        .with_plugins(Arc::new(PluginManager::from_clients(vec![failing_plugin])));
    let mut err_history = history.clone();
    assert!(matches!(
        err_agent
            .compact(&mut err_history, CompactionTrigger::Manual, None)
            .await,
        Err(CompactionError::Plugin(_))
    ));

    let mut empty_agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_plugins(compactor_plugin_manager("   \n  ").await);
    let mut empty_history = history;
    assert!(matches!(
        empty_agent
            .compact(&mut empty_history, CompactionTrigger::Manual, None)
            .await,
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

    let mut initial_active = store
        .lock()
        .expect("lock store")
        .load_active_messages("session-inc")
        .expect("load active messages");
    assert_eq!(initial_active.len(), 2);

    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_session(Arc::clone(&store), "session-inc")
        .with_plugins(plugins);

    // Active history is [prev_summary, u1], so cut = 1 (compacted_prefix_len == 1).
    let outcome = agent
        .compact(&mut initial_active, CompactionTrigger::Manual, None)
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
    let store = compacted_session_fixture();

    let fork_id = store
        .fork_session("session-post-compact", ForkPoint::UserTurn(1))
        .expect("fork after compaction")
        .id;

    let forked_active = store.load_active_messages(&fork_id).unwrap();
    assert_eq!(
        forked_active,
        vec![
            Message::user("u0"),
            Message::assistant("a0"),
            Message::user("u1"),
        ]
    );

    store
        .rewind(&fork_id, RewindTarget::BeforeUserTurn(1))
        .expect("rewind before u1");

    let rewound_active = store.load_active_messages(&fork_id).unwrap();
    assert_eq!(
        rewound_active,
        vec![Message::user("u0"), Message::assistant("a0")]
    );
}

#[tokio::test]
async fn auto_compact_re_injects_pinned_skills_and_deduplicates_against_always_active_and_matchers()
{
    let dir = tempdir().expect("create tempdir");
    let skills_root = dir.path().join("skills");
    let always_dir = skills_root.join("always-on");
    let pinned_dir = skills_root.join("pinned-write");
    std::fs::create_dir_all(&always_dir).expect("create always skill dir");
    std::fs::create_dir_all(&pinned_dir).expect("create pinned skill dir");
    std::fs::write(
        always_dir.join("SKILL.md"),
        indoc! {"
            ---
            name: always-on
            description: Always active skill
            activation: always
            ---
            ALWAYS_BODY
        "},
    )
    .expect("write always-on skill");
    std::fs::write(
        pinned_dir.join("SKILL.md"),
        indoc! {"
            ---
            name: pinned-write
            description: Pinned and tool-matched skill
            on-tools:
              - write
            ---
            PINNED_BODY
        "},
    )
    .expect("write pinned-write skill");
    let skills = Arc::new(SkillRegistry::discover(&[skills_root]));
    assert_eq!(skills.always_active().len(), 1);

    let mut cfg = auto_compact_config(true, 80);
    cfg.system = Some("initial-sys".to_owned());
    cfg.pinned_skills = vec![
        "always-on".to_owned(),
        "pinned-write".to_owned(),
        "pinned-write".to_owned(),
        "missing-skill".to_owned(),
    ];

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("out.txt"),
        text_turn("All done."),
    ]));
    let plugins = compactor_plugin_manager("## Goal\nCompacted summary").await;
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_skills(skills)
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(|| Some("fresh-sys".to_owned())));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("write out.txt"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;

    let tool_result = events.iter().find_map(|event| match event {
        AgentEvent::ToolResult { content, .. } => Some(content.as_str()),
        _ => None,
    });
    assert!(
        !tool_result.unwrap_or_default().contains("PINNED_BODY"),
        "matcher should not re-inject already pinned skill into tool result"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            ..
        }
    )));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);

    let first_sys = requests[0].system.as_deref().expect("turn 1 system");
    assert_eq!(
        first_sys.matches("ALWAYS_BODY").count(),
        0,
        "preloaded always-active skill should not be duplicated by pinned_skills"
    );
    assert_eq!(first_sys.matches("PINNED_BODY").count(), 1);

    let second_sys = requests[1].system.as_deref().expect("turn 2 system");
    assert!(second_sys.contains("fresh-sys"));
    assert_eq!(
        second_sys.matches("ALWAYS_BODY").count(),
        0,
        "preloaded always-active skill should stay deduplicated after compaction"
    );
    assert_eq!(second_sys.matches("PINNED_BODY").count(), 1);
}

#[test]
fn post_compaction_rewind_to_user_message_invalidates_compaction_and_reloads_from_sqlite() {
    let store = compacted_session_fixture();

    store
        .rewind("session-post-compact", RewindTarget::AfterUserTurn(0))
        .expect("rewind to u0 after compaction");

    let active = store.load_active_messages("session-post-compact").unwrap();
    assert_eq!(active, vec![Message::user("u0")]);
}

struct CountingConfirmHandler {
    approve: bool,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CompactionConfirmHandler for CountingConfirmHandler {
    async fn confirm(&self, _ctx: &CompactionConfirmContext) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.approve
    }
}

struct BlockingConfirmHandler {
    started: Arc<Notify>,
}

#[async_trait]
impl CompactionConfirmHandler for BlockingConfirmHandler {
    async fn confirm(&self, _ctx: &CompactionConfirmContext) -> bool {
        self.started.notify_one();
        std::future::pending::<bool>().await
    }
}

#[tokio::test]
async fn auto_compact_manual_mode_skips_auto_compaction() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("manual.txt"),
        text_turn("Done."),
    ]));
    let mut cfg = auto_compact_config(true, 80);
    cfg.compaction.mode = CompactionMode::Manual;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_plugins(compactor_plugin_manager("## Goal\nUnused").await);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier"),
                Message::assistant("reply"),
                Message::user("write manual.txt"),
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
}

#[tokio::test]
async fn auto_compact_confirm_mode_handles_approve_and_decline() {
    for (approve, turns, expect_compacted) in [
        (
            true,
            vec![
                high_usage_write_turn("approve.txt"),
                text_turn("Approved done."),
            ],
            true,
        ),
        (
            false,
            vec![
                high_usage_write_turn("decline1.txt"),
                high_usage_write_turn("decline2.txt"),
                text_turn("Declined done."),
            ],
            false,
        ),
    ] {
        let dir = tempdir().expect("create tempdir");
        let calls = Arc::new(AtomicUsize::new(0));
        let wire = Arc::new(ScriptedWire::from_turns(turns));
        let mut cfg = auto_compact_config(true, 80);
        cfg.compaction.mode = CompactionMode::Confirm;

        let agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .tools(stub_file_tools_registry())
            .config(cfg)
            .build()
            .with_plugins(compactor_plugin_manager("## Goal\nConfirmed summary").await)
            .with_compaction_confirm_handler(Arc::new(CountingConfirmHandler {
                approve,
                calls: Arc::clone(&calls),
            }));

        let events: Vec<AgentEvent> = agent
            .run(
                vec![
                    Message::user("earlier"),
                    Message::assistant("reply"),
                    Message::user("write confirm.txt"),
                ],
                RunOptions::default(),
            )
            .collect()
            .await;

        assert_eq!(calls.load(Ordering::SeqCst), 1, "approve={approve}");
        assert_eq!(
            events.iter().any(|ev| matches!(
                ev,
                AgentEvent::Compacted {
                    trigger: CompactionTrigger::Auto,
                    ..
                }
            )),
            expect_compacted,
            "approve={approve}"
        );
        if !approve {
            let requests = wire.recorded_requests();
            assert_eq!(requests.len(), 3, "declined run should finish all turns");
            let last_messages = &requests[2].messages;
            assert!(
                last_messages.iter().all(|msg| {
                    !serde_json::to_string(msg)
                        .expect("serialize message")
                        .contains(SUMMARY_OPEN_TAG)
                }),
                "declined compaction must not inject a compaction summary"
            );
            assert_eq!(last_messages[0], Message::user("earlier"));
        }
    }
}

#[tokio::test]
async fn auto_compact_confirm_mode_handles_no_handler_and_cancel() {
    // 1. No handler attached: skips without compacting.
    {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::from_turns([
            high_usage_write_turn("no_handler.txt"),
            text_turn("No handler done."),
        ]));
        let mut cfg = auto_compact_config(true, 80);
        cfg.compaction.mode = CompactionMode::Confirm;

        let agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .tools(stub_file_tools_registry())
            .config(cfg)
            .build()
            .with_plugins(compactor_plugin_manager("## Goal\nUnused").await);

        let events: Vec<AgentEvent> = agent
            .run(
                vec![
                    Message::user("earlier"),
                    Message::assistant("reply"),
                    Message::user("write no_handler.txt"),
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
    }

    // 2. Cancellation while awaiting confirmation aborts cleanly without compacting.
    {
        let dir = tempdir().expect("create tempdir");
        let started = Arc::new(Notify::new());
        let wire = Arc::new(ScriptedWire::from_turns([
            high_usage_write_turn("cancel.txt"),
            text_turn("Should not run"),
        ]));
        let mut cfg = auto_compact_config(true, 80);
        cfg.compaction.mode = CompactionMode::Confirm;

        let agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .tools(stub_file_tools_registry())
            .config(cfg)
            .build()
            .with_plugins(compactor_plugin_manager("## Goal\nUnused").await)
            .with_compaction_confirm_handler(Arc::new(BlockingConfirmHandler {
                started: Arc::clone(&started),
            }));

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let mut stream = agent.run(
            vec![
                Message::user("earlier"),
                Message::assistant("reply"),
                Message::user("write cancel.txt"),
            ],
            RunOptions::default().with_cancel(cancel),
        );

        let cancel_task = tokio::spawn(async move {
            started.notified().await;
            cancel_clone.cancel();
        });

        let events: Vec<AgentEvent> = stream.by_ref().collect().await;
        cancel_task.await.expect("cancel task");
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, AgentEvent::Compacted { .. }))
        );
        assert_eq!(wire.recorded_requests().len(), 1);
    }
}

#[test]
fn auto_compaction_guard_enforces_cooldown_and_high_water_lock() {
    let mut guard = AutoCompactionGuard::default();
    assert!(guard.can_attempt(1));

    guard.record_compacted(1);
    // Usage dropped below threshold on turn 2 -> unlocks high-water, cooldown still active.
    guard.observe_turn_usage(4_000, 8_000);
    assert!(!guard.can_attempt(2));
    assert!(!guard.can_attempt(1 + DEFAULT_AUTO_COMPACT_COOLDOWN_TURNS - 1));
    assert!(guard.can_attempt(1 + DEFAULT_AUTO_COMPACT_COOLDOWN_TURNS));

    // Compact again, but next turn still stays at/above threshold -> high-water lock engages.
    guard.record_compacted(4);
    guard.observe_turn_usage(8_500, 8_000);
    assert!(!guard.can_attempt(10));

    // Once usage drops below threshold, high-water lock clears.
    guard.observe_turn_usage(5_000, 8_000);
    assert!(guard.can_attempt(10));

    // Decline locks for the remainder of the run.
    guard.record_declined();
    assert!(!guard.can_attempt(100));
}

#[tokio::test]
async fn auto_compact_high_water_loop_guard_prevents_repeated_compaction_across_turns() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("f1.txt"),
        high_usage_write_turn("f2.txt"),
        high_usage_write_turn("f3.txt"),
        high_usage_write_turn("f4.txt"),
        high_usage_write_turn("f5.txt"),
        text_turn("Done."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(auto_compact_config(true, 80))
        .build()
        .with_plugins(compactor_plugin_manager("## Goal\nCompacted once").await);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier"),
                Message::assistant("reply"),
                Message::user("run several turns"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;

    let compact_count = events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                AgentEvent::Compacted {
                    trigger: CompactionTrigger::Auto,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        compact_count, 1,
        "high-water lock should prevent repeated auto-compaction when usage stays above threshold"
    );
    assert_eq!(wire.recorded_requests().len(), 6);
}

#[tokio::test]
async fn session_start_context_persists_across_auto_compaction_without_duplicating_messages() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("startup.txt"),
        text_turn("Finished."),
    ]));
    let hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::SessionStart,
        matchers: Vec::new(),
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            r#"printf '{"systemMessage":"STARTUP_PACKET_MARKER"}'"#.into(),
        ],
        timeout_ms: Some(5_000),
        on_error: crate::hooks::HookErrorPolicy::Allow,
    }]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(auto_compact_config(true, 80))
        .build()
        .with_hooks(hooks)
        .with_plugins(compactor_plugin_manager("## Goal\nCompacted summary").await)
        .with_system_refresher(Arc::new(|| Some("REFRESHED_BASE_SYSTEM".into())));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier"),
                Message::assistant("reply"),
                Message::user("write startup.txt"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Compacted { .. }))
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    let turn1_sys = requests[0].system.as_deref().expect("turn 1 system");
    assert!(turn1_sys.contains("STARTUP_PACKET_MARKER"));

    let turn2_sys = requests[1].system.as_deref().expect("turn 2 system");
    assert!(turn2_sys.contains("REFRESHED_BASE_SYSTEM"));
    assert_eq!(turn2_sys.matches("STARTUP_PACKET_MARKER").count(), 1);
    for msg in &requests[1].messages {
        let serialized = serde_json::to_string(msg).expect("serialize message");
        assert!(
            !serialized.contains("STARTUP_PACKET_MARKER"),
            "SessionStart context must stay in system prompt, not messages"
        );
    }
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

fn compacted_session_fixture() -> SessionStore {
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
        .into_store();

    let initial_active = store.load_active_messages("session-post-compact").unwrap();
    assert_eq!(initial_active.len(), 3);

    store
}
