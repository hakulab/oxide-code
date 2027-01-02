use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt as _;
use indoc::indoc;
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::Notify;

use super::super::compaction::AutoCompactionGuard;
use super::super::{
    AgentConfig, AgentEvent, CancellationToken, RunOptions, SessionMode, SteeringMode,
    SteeringSender, steering_channel,
};
use super::{
    auto_compact_config, compactor_plugin, high_usage_write_turn, stub_file_tools_registry,
    tool_results_from_events,
};
use crate::client::{ResponseEvent, StopReason, Usage, Wire};
use crate::compaction::{
    CompactionError, CompactionTrigger, SUMMARY_OPEN_TAG, has_leading_compaction_summary,
};
use crate::context::compute_agent_context_metadata;
use crate::hooks::{HookEvent, HookRunner};
use crate::message::Message;
use crate::plugin::{PluginManager, PluginManifest, RpcError};
use crate::prompt::PromptTokenBreakdown;
use crate::session::{ForkPoint, RewindTarget, SessionStore};
use crate::subagent::ResolvedModelTarget;
use crate::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedTurn, ScriptedWire, SessionSeed,
    TEST_MODEL, TEST_MODEL_ALT, command_hook, events_turn, hook_response, test_manifest, text_turn,
    text_turn_with_usage,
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
    let plugins = compactor_plugin("## Goal\nPlugin summary").await;

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.keep_recent_tokens = 0;

    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_session(Arc::clone(&store), "session-compact")
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(|_| (Some("refreshed system".into()), None)));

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
    assert_eq!(latest.summary, "## Goal\nPlugin summary");
    assert_eq!(latest.archived_start_seq, Some(0));
    assert_eq!(latest.archived_end_seq, Some(1));
    assert_eq!(
        latest.metadata().archived_session_id.as_deref(),
        Some("session-compact")
    );
    assert_eq!(latest.metadata().archived_seq_range, Some((0, 1)));
    assert_eq!(
        outcome.metadata,
        latest.metadata(),
        "in-memory outcome metadata should match persisted compaction record"
    );
}

#[tokio::test]
async fn manual_compaction_keeps_a_literal_summary_prompt_in_the_plugin_request() {
    let dir = tempdir().expect("create tempdir");
    let prompt = "<compaction-summary>quoted text</compaction-summary>";
    let mut history = vec![Message::user(prompt), Message::user("next")];
    let store = SessionSeed::new("quoted")
        .messages(history.clone())
        .into_shared_store();
    let plugin = ScriptedPlugin::new(PluginManifest {
        compaction: true,
        ..test_manifest("compactor")
    })
    .on_request("compaction/compact", move |params| {
        assert_eq!(params["messages"], json!([Message::user(prompt)]));
        assert!(params["previous_summary"].is_null());
        ScriptedReply::Result(json!({ "summary": "Quoted text." }))
    })
    .connect()
    .await
    .expect("connect compactor");
    let mut agent = AgentTestBuilder::new(dir.path())
        .config(auto_compact_config(true, 80))
        .build()
        .with_session(store, "quoted")
        .with_plugins(Arc::new(PluginManager::from_clients(vec![Arc::new(
            plugin,
        )])));

    agent
        .compact(&mut history, CompactionTrigger::Manual, None)
        .await
        .expect("compact quoted prompt");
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
        .with_plugins(compactor_plugin("   \n  ").await);
    let mut empty_history = history;
    assert!(matches!(
        empty_agent
            .compact(&mut empty_history, CompactionTrigger::Manual, None)
            .await,
        Err(CompactionError::EmptySummary)
    ));
}

#[tokio::test]
async fn detached_compact_and_commit_compaction_persists_epoch_and_updates_messages() {
    let dir = tempdir().expect("create tempdir");
    let mut history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let store = SessionSeed::new("session-detached")
        .title("Detached")
        .messages(history.clone())
        .into_shared_store();
    let plugins = compactor_plugin("## Goal\nDetached summary").await;

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.keep_recent_tokens = 0;

    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_session(Arc::clone(&store), "session-detached")
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(|_| {
            (Some("refreshed detached system".into()), None)
        }));

    let prepared = agent
        .compact_detached(
            history.clone(),
            CompactionTrigger::Manual,
            Some("focus on detached".into()),
            CancellationToken::new(),
        )
        .await
        .expect("detached compaction should not be cancelled")
        .expect("prepare detached compaction");

    assert!(prepared.matches_history(&history));
    let mut diverged = history.clone();
    diverged.push(Message::user("extra turn"));
    assert!(!prepared.matches_history(&diverged));

    let outcome = agent
        .commit_compaction_async(prepared, &mut history)
        .await
        .expect("commit compaction");

    assert_eq!(history.len(), 2);
    assert_eq!(history[1], Message::user("second"));
    assert_eq!(outcome.before_messages, 3);
    assert_eq!(outcome.after_messages, 2);
    assert_eq!(
        agent.config.system.as_deref(),
        Some("refreshed detached system")
    );

    let guard = store.lock().expect("lock store");
    let latest = guard
        .latest_compaction("session-detached")
        .expect("load latest compaction")
        .expect("persisted compaction");
    assert_eq!(latest.up_to_seq, 1);
    assert_eq!(latest.trigger, "manual");
    assert_eq!(latest.summary, "## Goal\nDetached summary");
    assert_eq!(latest.archived_start_seq, Some(0));
    assert_eq!(latest.archived_end_seq, Some(1));
    assert_eq!(
        latest.metadata().archived_session_id.as_deref(),
        Some("session-detached")
    );
    assert_eq!(latest.metadata().archived_seq_range, Some((0, 1)));
    assert_eq!(outcome.metadata, latest.metadata());

    let reloaded = guard
        .load_active_messages("session-detached")
        .expect("reload active messages");
    assert_eq!(reloaded, history);

    let epochs = guard
        .list_session_epochs("session-detached")
        .expect("list session epochs");
    assert_eq!(epochs.len(), 2);
    assert!(!epochs[0].is_current);
    assert!(epochs[1].is_current);
}

#[tokio::test]
async fn commit_compaction_rejects_stale_history_without_overwriting_messages_or_db() {
    let dir = tempdir().expect("create tempdir");
    let initial = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let store = SessionSeed::new("session-stale-commit")
        .title("Stale Commit")
        .messages(initial.clone())
        .into_shared_store();
    let plugins = compactor_plugin("## Goal\nDetached summary").await;

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.keep_recent_tokens = 0;

    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_session(Arc::clone(&store), "session-stale-commit")
        .with_plugins(plugins);

    let prepared = agent
        .compact_detached(
            initial.clone(),
            CompactionTrigger::Manual,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("not cancelled")
        .expect("prepare detached compaction");

    let mut newer_history = initial;
    newer_history.push(Message::assistant("newer reply"));
    let snapshot_before = newer_history.clone();

    let err = agent
        .commit_compaction_async(prepared, &mut newer_history)
        .await
        .expect_err("stale prepared compaction must fail");
    assert!(matches!(
        err,
        CompactionError::Session(crate::session::SessionError::ConcurrentWrite { .. })
    ));
    assert_eq!(
        newer_history, snapshot_before,
        "stale commit must not overwrite newer in-memory messages"
    );
    assert_eq!(
        store
            .lock()
            .expect("lock store")
            .latest_compaction("session-stale-commit")
            .expect("latest compaction"),
        None,
        "stale commit must not persist a compaction record"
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
            "zero pct skips auto-compaction",
            true,
            0,
            false,
            vec![text_turn("All done.")],
            "next turn",
            false,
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
        let plugins = compactor_plugin(plugin_summary).await;
        let mut agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .tools(stub_file_tools_registry())
            .config(auto_compact_config(enabled, pct))
            .build()
            .with_plugins(plugins);
        if refresh_system {
            agent = agent.with_system_refresher(Arc::new(|_| (Some("fresh-sys".into()), None)));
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
    let plugins = compactor_plugin("Updated summary").await;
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
        .fork_session("session-post-compact", ForkPoint::UserTurn(1), None)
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

async fn post_tool_tag_probe_plugin(
    seen_post_tags: Arc<Mutex<Vec<Vec<String>>>>,
) -> Arc<crate::plugin::PluginClient> {
    let mut hook_manifest = test_manifest("skills-hook");
    hook_manifest
        .hooks
        .push(crate::plugin::PluginHookSubscription {
            event: HookEvent::PostToolUse,
            matchers: Vec::new(),
            on_error: crate::hooks::HookErrorPolicy::Allow,
            stage: None,
        });
    Arc::new(
        ScriptedPlugin::new(hook_manifest)
            .on_request("hook/invoke", move |params| {
                let active: Vec<String> = params["active_context_tags"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                seen_post_tags
                    .lock()
                    .expect("lock seen_post_tags")
                    .push(active.clone());
                if active.iter().any(|tag| tag == "skill:pinned-write") {
                    ScriptedReply::Result(json!({}))
                } else {
                    ScriptedReply::Result(json!({
                        "systemMessage": "PINNED_BODY",
                        "hookSpecificOutput": { "contextTags": ["skill:pinned-write"] }
                    }))
                }
            })
            .connect()
            .await
            .expect("connect hook plugin"),
    )
}

#[tokio::test]
async fn auto_compact_preserves_preloaded_context_tags_and_refreshes_system_prompt() {
    let dir = tempdir().expect("create tempdir");

    let mut cfg = auto_compact_config(true, 80);
    cfg.system = Some("initial-sys".to_owned());
    cfg.preloaded_context_tags = vec![
        "skill:always-on".to_owned(),
        "skill:pinned-write".to_owned(),
    ];

    let seen_post_tags = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let hook_plugin = post_tool_tag_probe_plugin(Arc::clone(&seen_post_tags)).await;

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("out.txt"),
        events_turn([
            ResponseEvent::ToolCall {
                id: "c_post".to_owned(),
                name: "write".to_owned(),
                arguments: json!({ "path": "out2.txt", "content": "after" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("All done."),
    ]));
    let plugins = compactor_plugin("## Goal\nCompacted summary").await;
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_hooks(HookRunner::new(Vec::new()).with_plugins(vec![hook_plugin]))
        .with_plugins(plugins)
        .with_permission_handler(Arc::new(super::FixedPermissionHandler(
            crate::hooks::PermissionDecision::Allow,
        )))
        .with_system_refresher(Arc::new(|_| (Some("fresh-sys".to_owned()), None)));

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

    let tool_results = tool_results_from_events(&events);
    assert_eq!(tool_results.len(), 2);
    for (result, is_error) in tool_results {
        assert!(!is_error, "write tool should succeed: {result}");
        assert!(
            !result.contains("PINNED_BODY"),
            "hook should see preloaded context tag before and after compaction: {result}"
        );
    }
    let observed = seen_post_tags.lock().expect("lock seen_post_tags");
    assert_eq!(observed.len(), 2);
    assert!(
        observed
            .iter()
            .all(|tags| tags.iter().any(|tag| tag == "skill:pinned-write")),
        "both pre- and post-compaction PostToolUse hooks must see skill:pinned-write: {observed:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            ..
        }
    )));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].system.as_deref(), Some("initial-sys"));
    assert_eq!(requests[1].system.as_deref(), Some("fresh-sys"));
    assert_eq!(requests[2].system.as_deref(), Some("fresh-sys"));
}

#[tokio::test]
async fn agent_pre_compact_forwards_prefix_tags_and_pinned_context_and_attaches_preserved_block() {
    let dir = tempdir().expect("create tempdir");
    let captured = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_cb = Arc::clone(&captured);

    let mut hook_manifest = test_manifest("skills-compact");
    hook_manifest
        .hooks
        .push(crate::plugin::PluginHookSubscription {
            event: HookEvent::PreCompact,
            matchers: Vec::new(),
            on_error: crate::hooks::HookErrorPolicy::Allow,
            stage: None,
        });
    let hook_plugin = Arc::new(
        ScriptedPlugin::new(hook_manifest)
            .on_request("hook/invoke", move |params| {
                captured_cb.lock().expect("lock captured").push(params);
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "preservedContext": "<active-skills>\n<skill name=\"rust\">\nBody\n</skill>\n</active-skills>",
                        "preservedContextTags": ["skill:rust"]
                    }
                }))
            })
            .connect()
            .await
            .expect("connect pre-compact plugin"),
    );

    let mut cfg = auto_compact_config(true, 80);
    cfg.compaction.keep_recent_tokens = 1;
    cfg.pinned_context = vec!["review".to_owned()];

    let plugins = compactor_plugin("## Goal\nCompacted summary").await;
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::new(ScriptedWire::from_turns([])))
        .config(cfg)
        .build()
        .with_hooks(HookRunner::new(Vec::new()).with_plugins(vec![hook_plugin]))
        .with_plugins(plugins);

    let mut history = vec![
        Message::user("first turn").with_context_tags(vec!["skill:rust".to_owned()]),
        Message::assistant("first reply"),
        Message::user("recent turn"),
        Message::assistant("recent reply"),
    ];
    let outcome = agent
        .compact(&mut history, CompactionTrigger::Manual, None)
        .await
        .expect("manual compaction succeeds");

    let recorded = captured.lock().expect("lock captured");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["active_context_tags"], json!(["skill:rust"]));
    assert_eq!(recorded[0]["pinned_context"], json!(["review"]));
    assert_eq!(outcome.preserved_context_tags, vec!["skill:rust"]);
    assert!(outcome.summary.contains("<active-skills>"));
    assert_eq!(
        history[0].content,
        vec![crate::message::ContentBlock::text(outcome.summary.clone())]
    );
    assert_eq!(history[0].context_tags, vec!["skill:rust"]);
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

#[tokio::test(start_paused = true)]
async fn auto_compact_retries_transient_failure_and_succeeds() {
    let dir = tempdir().expect("create tempdir");
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_ref = Arc::clone(&attempts);
    let flaky_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("flaky-compactor")
        })
        .on_request("compaction/compact", move |_| {
            let n = attempts_ref.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ScriptedReply::Error(RpcError::internal_error("transient upstream timeout"))
            } else {
                ScriptedReply::Result(json!({ "summary": "## Goal\nRecovered summary" }))
            }
        })
        .connect()
        .await
        .expect("connect flaky compactor"),
    );

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("flaky.txt"),
        text_turn("Recovered."),
    ]));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(auto_compact_config(true, 80))
        .build()
        .with_plugins(Arc::new(PluginManager::from_clients(vec![flaky_plugin])));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier"),
                Message::assistant("reply"),
                Message::user("write flaky.txt"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let compacting: Vec<(u32, u32)> = events
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::Compacting {
                attempt,
                max_attempts,
            } => Some((*attempt, *max_attempts)),
            _ => None,
        })
        .collect();
    assert_eq!(compacting, vec![(1, 5), (2, 5)]);
    let compacted_messages = events.iter().find_map(|ev| match ev {
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            messages,
            ..
        } => Some(messages),
        _ => None,
    });
    let compacted_messages = compacted_messages.expect("expected auto-compacted event");
    assert!(
        has_leading_compaction_summary(compacted_messages),
        "Compacted event messages must start with a compaction summary"
    );
    assert!(
        compacted_messages.len() >= 2,
        "Compacted event messages must retain kept recent turns"
    );
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::CompactionFailed { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn auto_compact_exhausted_retries_emits_failure_trips_breaker_and_resets_below_threshold() {
    let dir = tempdir().expect("create tempdir");
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_ref = Arc::clone(&attempts);
    let failing_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("failing-compactor")
        })
        .on_request("compaction/compact", move |_| {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            ScriptedReply::Error(RpcError::internal_error("backend unavailable"))
        })
        .connect()
        .await
        .expect("connect failing compactor"),
    );

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("f1.txt"),
        high_usage_write_turn("f2.txt"),
        low_usage_write_turn("low.txt"),
        high_usage_write_turn("f3.txt"),
        text_turn("Finished."),
    ]));
    let mut cfg = auto_compact_config(true, 80);
    cfg.compaction.max_attempts = 2;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_plugins(Arc::new(PluginManager::from_clients(vec![failing_plugin])));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier"),
                Message::assistant("reply"),
                Message::user("run turns"),
            ],
            RunOptions::default(),
        )
        .collect()
        .await;

    // 2 attempts after f1.txt (trips breaker -> skipped after f2.txt), reset after low.txt, then
    // 2 more attempts after f3.txt.
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    let failures: Vec<(u32, &str)> = events
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::CompactionFailed { error, attempts } => Some((*attempts, error.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 2);
    for (count, err) in failures {
        assert_eq!(count, 2);
        assert!(err.contains("backend unavailable"));
    }
    assert_eq!(wire.recorded_requests().len(), 5);
}

#[tokio::test(start_paused = true)]
async fn auto_compact_transient_failure_recovers_after_cooldown_and_succeeds() {
    let dir = tempdir().expect("create tempdir");
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_ref = Arc::clone(&attempts);
    let flaky_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("cooldown-compactor")
        })
        .on_request("compaction/compact", move |_| {
            let n = attempts_ref.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                ScriptedReply::Error(RpcError::internal_error("transient 503"))
            } else {
                ScriptedReply::Result(json!({ "summary": "## Goal\nRecovered after cooldown" }))
            }
        })
        .connect()
        .await
        .expect("connect cooldown compactor"),
    );

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("f1.txt"),
        high_usage_write_turn("f2.txt"),
        text_turn("Paused."),
        high_usage_write_turn("f3.txt"),
        text_turn("Recovered."),
    ]));
    let mut cfg = auto_compact_config(true, 80);
    cfg.compaction.max_attempts = 2;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_plugins(Arc::new(PluginManager::from_clients(vec![flaky_plugin])));

    let initial_history = vec![
        Message::user("earlier"),
        Message::assistant("reply"),
        Message::user("run turns"),
    ];
    let first_events: Vec<AgentEvent> = agent
        .run(initial_history, RunOptions::default())
        .collect()
        .await;

    // 2 failed attempts after f1.txt enter cooldown, so f2.txt skips compaction while above
    // threshold.
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        first_events
            .iter()
            .filter(|ev| matches!(ev, AgentEvent::CompactionFailed { attempts: 2, .. }))
            .count(),
        1
    );
    assert!(
        !first_events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Compacted { .. }))
    );

    let mut next_history = first_events
        .into_iter()
        .find_map(|ev| match ev {
            AgentEvent::Done { messages, .. } => Some(messages),
            _ => None,
        })
        .expect("first run should finish with Done");
    next_history.push(Message::user("continue after cooldown"));

    tokio::time::advance(Duration::from_secs(61)).await;

    let second_events: Vec<AgentEvent> = agent
        .run(next_history, RunOptions::default())
        .collect()
        .await;

    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert!(second_events.iter().any(|ev| matches!(
        ev,
        AgentEvent::Compacted {
            trigger: CompactionTrigger::Auto,
            ..
        }
    )));
    assert!(
        !second_events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::CompactionFailed { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn auto_compact_cancel_during_retry_backoff_aborts_immediately() {
    let dir = tempdir().expect("create tempdir");
    let attempts = Arc::new(AtomicUsize::new(0));
    let first_failed = Arc::new(Notify::new());
    let attempts_ref = Arc::clone(&attempts);
    let failed_notify = Arc::clone(&first_failed);
    let failing_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("cancel-compactor")
        })
        .on_request("compaction/compact", move |_| {
            attempts_ref.fetch_add(1, Ordering::SeqCst);
            failed_notify.notify_one();
            ScriptedReply::Error(RpcError::internal_error("transient error"))
        })
        .connect()
        .await
        .expect("connect cancel compactor"),
    );

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("cancel.txt"),
        text_turn("Should not run."),
    ]));
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(auto_compact_config(true, 80))
        .build()
        .with_plugins(Arc::new(PluginManager::from_clients(vec![failing_plugin])));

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
        first_failed.notified().await;
        cancel_clone.cancel();
    });

    let events: Vec<AgentEvent> = stream.by_ref().collect().await;
    cancel_task.await.expect("cancel task");

    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(!events.iter().any(|ev| matches!(
        ev,
        AgentEvent::Compacted { .. } | AgentEvent::CompactionFailed { .. }
    )));
    assert_eq!(wire.recorded_requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn auto_compact_high_water_loop_guard_warns_and_prevents_repeated_compaction() {
    let dir = tempdir().expect("create tempdir");
    let low_usage_write_turn = events_turn([
        ResponseEvent::ToolCall {
            id: "c_low".into(),
            name: "write".into(),
            arguments: json!({ "path": "low.txt", "content": "hi\n" }),
            thought_signature: None,
            wire: None,
        },
        ResponseEvent::Usage(Usage {
            input_tokens: 1_000,
            output_tokens: 100,
            ..Usage::default()
        }),
        ResponseEvent::Done(StopReason::ToolUse),
    ]);
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("f1.txt"),
        high_usage_write_turn("f2.txt"),
        high_usage_write_turn("f3.txt"),
        text_turn("Paused."),
        high_usage_write_turn("f4.txt"),
        high_usage_write_turn("f5.txt"),
        low_usage_write_turn,
        high_usage_write_turn("f6.txt"),
        text_turn("Done."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(auto_compact_config(true, 80))
        .build()
        .with_plugins(compactor_plugin("## Goal\nCompacted once").await);

    let first_events: Vec<AgentEvent> = agent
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

    let mut next_history = first_events
        .iter()
        .find_map(|ev| match ev {
            AgentEvent::Done { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .expect("first run should finish with Done");
    next_history.push(Message::user("continue after cooldown window"));

    // Advancing past the transient-failure cooldown must NOT clear a post-compaction high-water
    // lockout. Only a below-threshold turn resets it.
    tokio::time::advance(Duration::from_secs(61)).await;

    let second_events: Vec<AgentEvent> = agent
        .run(next_history, RunOptions::default())
        .collect()
        .await;
    let events: Vec<AgentEvent> = first_events.into_iter().chain(second_events).collect();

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
        compact_count, 2,
        "high-water breaker should stay latched across cooldown until a below-threshold turn resets it"
    );
    let warnings: Vec<&str> = events
        .iter()
        .filter_map(|ev| match ev {
            AgentEvent::CompactionWarning(msg) => Some(msg.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("remains at or above the threshold"));
    assert!(warnings[0].contains("/compact"));
    assert_eq!(wire.recorded_requests().len(), 9);
}

#[tokio::test]
async fn session_start_context_persists_across_auto_compaction_without_duplicating_messages() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("startup.txt"),
        text_turn("Finished."),
    ]));
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::SessionStart,
        None,
        hook_response(r#"{"systemMessage":"STARTUP_PACKET_MARKER"}"#),
    )]);

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(auto_compact_config(true, 80))
        .build()
        .with_hooks(hooks)
        .with_plugins(compactor_plugin("## Goal\nCompacted summary").await)
        .with_system_refresher(Arc::new(|_| (Some("REFRESHED_BASE_SYSTEM".into()), None)));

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

#[tokio::test]
async fn auto_compact_without_system_refresher_does_not_duplicate_session_context() {
    let dir = tempdir().expect("create tempdir");

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("startup.txt"),
        low_usage_write_turn("after-compact.txt"),
        text_turn("Finished."),
    ]));
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::SessionStart,
        None,
        hook_response(r#"{"systemMessage":"STARTUP_PACKET_MARKER"}"#),
    )]);

    let mut cfg = auto_compact_config(true, 80);
    cfg.system = Some("STATIC_BASE_SYSTEM".into());
    cfg.preloaded_context_tags = vec!["skill:pinned-skill".into()];
    cfg.session_mode = SessionMode::Yolo;

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_hooks(hooks)
        .with_plugins(compactor_plugin("## Goal\nCompacted summary").await);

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

    let tool_results = tool_results_from_events(&events);
    assert_eq!(tool_results.len(), 2);
    assert!(!tool_results[0].1);
    assert!(!tool_results[1].1);
    assert!(tool_results[1].0.contains("Wrote after-compact.txt"));

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let turn2_sys = requests[1].system.as_deref().expect("turn 2 system");
    assert!(turn2_sys.contains("STATIC_BASE_SYSTEM"));
    assert_eq!(
        turn2_sys.matches("STARTUP_PACKET_MARKER").count(),
        1,
        "session_start_context must not be duplicated when system_refresher is None"
    );
}

#[tokio::test]
async fn mid_run_auto_compaction_flushes_turns_and_steering_across_multiple_epochs() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("session-mid-run")
        .title("MidRunCompact")
        .messages([Message::user("start task")])
        .into_shared_store();

    let (steer_tx, steer_rx) = steering_channel();
    steer_tx
        .send("Mid-run steering note", SteeringMode::Queue)
        .expect("queue steering");

    let plugins = multi_epoch_compactor_plugin(steer_tx.clone()).await;

    let wire = Arc::new(ScriptedWire::from_turns([
        scripted_write_usage_turn("c1", "step1.txt", "one", 8_500),
        // Low usage resets the high-water breaker so the next high-usage turn can trigger
        // compaction again.
        scripted_write_usage_turn("c2", "step2.txt", "two", 2_000),
        scripted_write_usage_turn("c3", "step3.txt", "three", 8_600),
        text_turn("All steps complete."),
    ]));

    let mut cfg = auto_compact_config(true, 80);
    cfg.max_turns = Some(6);
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_session(Arc::clone(&store), "session-mid-run")
        .with_plugins(plugins);

    let initial_messages = store
        .lock()
        .expect("lock store")
        .load_active_messages("session-mid-run")
        .expect("load initial active messages");
    let prior_count = initial_messages.len();

    let events: Vec<AgentEvent> = agent
        .run(
            initial_messages,
            RunOptions::default().with_steering(steer_rx),
        )
        .collect()
        .await;

    let compacted_count = events
        .iter()
        .filter(|ev| matches!(ev, AgentEvent::Compacted { .. }))
        .count();
    assert_eq!(compacted_count, 2, "expected two mid-run auto-compactions");

    let final_messages = match events.last() {
        Some(AgentEvent::Done { messages, .. }) => messages.clone(),
        other => panic!("expected Done event, got {other:?}"),
    };

    let guard = store.lock().expect("lock store");
    guard
        .append_turn_messages("session-mid-run", &final_messages, prior_count, true)
        .expect("append turn messages");

    let reloaded = guard
        .load_active_messages("session-mid-run")
        .expect("reload active messages");
    assert_eq!(
        reloaded, final_messages,
        "reloaded active messages must match Done messages exactly with no drops or duplicates"
    );

    let all_stored = guard
        .load_messages("session-mid-run")
        .expect("load all stored messages");
    assert_eq!(all_stored.len(), 10);
    assert_eq!(all_stored[0].message, Message::user("start task"));
    assert_eq!(
        all_stored[3].message,
        Message::user("Mid-run steering note")
    );
    assert_eq!(all_stored[6].message, Message::user("Second steering turn"));
    assert_eq!(
        all_stored[9].message,
        Message::assistant("All steps complete.")
    );

    let epochs = guard
        .list_session_epochs("session-mid-run")
        .expect("list session epochs");
    assert_eq!(
        epochs.len(),
        3,
        "expected 2 compacted epochs + current epoch"
    );
    assert!(epochs[0].end_seq < epochs[1].end_seq);
    assert!(epochs[2].is_current);
}

#[tokio::test]
async fn auto_compaction_skips_when_effective_threshold_is_zero() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        scripted_write_usage_turn("zero-1", "out.txt", "ok\n", 5_000),
        text_turn("done"),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.enabled = true;
    cfg.compaction.keep_recent_tokens = 0;
    cfg.compaction.reserve_tokens = 12_000;
    cfg.context_window = Some(10_000);
    assert_eq!(cfg.compaction.effective_threshold(10_000), 0);

    let agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .build()
        .with_plugins(compactor_plugin("## Summary").await);

    let history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let events: Vec<AgentEvent> = agent.run(history, RunOptions::default()).collect().await;

    assert_eq!(
        wire.recorded_requests().len(),
        2,
        "expected Turn 1 tool call and Turn 2 text reply"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AgentEvent::Compacting { .. }
                | AgentEvent::Compacted { .. }
                | AgentEvent::CompactionWarning(_)
        )),
        "zero threshold should skip auto-compaction and warning: {events:?}"
    );

    let mut guard = AutoCompactionGuard::default();
    guard.record_compacted();
    assert!(!guard.observe_turn_usage(5_000, 0));
    assert!(guard.can_attempt());
}

#[tokio::test]
async fn compaction_preserves_refreshed_prompt_token_breakdown() {
    let dir = tempdir().expect("create tempdir");
    let mut history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let plugins = compactor_plugin("## Goal\nCompacted summary").await;

    let initial_breakdown = PromptTokenBreakdown {
        instructions_tokens: 100,
        skills_tokens: 40,
        mcp_index_tokens: 20,
        total_tokens: 160,
    };
    let refreshed_breakdown = PromptTokenBreakdown {
        instructions_tokens: 120,
        skills_tokens: 55,
        mcp_index_tokens: 35,
        total_tokens: 210,
    };

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some("initial system".into());
    cfg.system_breakdown = Some(initial_breakdown);
    cfg.compaction.keep_recent_tokens = 0;

    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(move |_| {
            (Some("refreshed system".into()), Some(refreshed_breakdown))
        }));

    _ = agent
        .compact(&mut history, CompactionTrigger::Manual, None)
        .await
        .expect("manual compact");

    assert_eq!(agent.config.system.as_deref(), Some("refreshed system"));
    assert_eq!(agent.config.system_breakdown, Some(refreshed_breakdown));
    let metadata = compute_agent_context_metadata(&agent);
    assert_eq!(metadata.prompt_breakdown, refreshed_breakdown);
}

#[tokio::test]
async fn switch_model_and_compact_pass_active_model_to_system_refresher() {
    let dir = tempdir().expect("create tempdir");
    let mut history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ];
    let plugins = compactor_plugin("## Goal\nCompacted summary").await;

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some(format!("system for {TEST_MODEL}"));
    cfg.compaction.keep_recent_tokens = 0;

    let seen_models = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&seen_models);
    let mut agent = AgentTestBuilder::new(dir.path())
        .config(cfg)
        .build()
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(move |model| {
            recorded
                .lock()
                .expect("lock seen models")
                .push(model.to_owned());
            (Some(format!("system for {model}")), None)
        }));

    let target = ResolvedModelTarget {
        wire: Arc::new(ScriptedWire::from_turns([])),
        model: TEST_MODEL_ALT.to_owned(),
        provider: None,
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
        catalog_model: None,
        resolution: crate::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&target);

    assert_eq!(
        agent.config.system.as_deref(),
        Some(format!("system for {TEST_MODEL_ALT}").as_str())
    );
    assert_eq!(
        *seen_models.lock().expect("lock seen models"),
        vec![TEST_MODEL_ALT]
    );

    agent.apply_model_target(&target);

    assert_eq!(
        *seen_models.lock().expect("lock seen models"),
        vec![TEST_MODEL_ALT]
    );

    _ = agent
        .compact(&mut history, CompactionTrigger::Manual, None)
        .await
        .expect("manual compact after model switch");

    assert_eq!(
        agent.config.system.as_deref(),
        Some(format!("system for {TEST_MODEL_ALT}").as_str())
    );
    assert_eq!(
        *seen_models.lock().expect("lock seen models"),
        vec![TEST_MODEL_ALT, TEST_MODEL_ALT]
    );

    agent.refresh_system_prompt();

    assert_eq!(
        agent.config.system.as_deref(),
        Some(format!("system for {TEST_MODEL_ALT}").as_str())
    );
    assert_eq!(
        *seen_models.lock().expect("lock seen models"),
        vec![TEST_MODEL_ALT, TEST_MODEL_ALT, TEST_MODEL_ALT]
    );
}

#[tokio::test]
async fn consecutive_text_only_runs_pause_auto_compaction_until_usage_drops_or_manual_compaction() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("high usage", 8_500, 50),
        text_turn_with_usage("still high after compaction", 8_500, 50),
        text_turn_with_usage("below threshold", 2_000, 50),
        text_turn_with_usage("high again", 8_500, 50),
        text_turn_with_usage("still high", 8_500, 50),
        text_turn_with_usage("high after manual compaction", 8_500, 50),
        text_turn_with_usage("back below threshold", 2_000, 50),
    ]));
    let mut agent = AgentTestBuilder::new(dir.path())
        .config(auto_compact_config(true, 80))
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_plugins(compactor_plugin("## Summary\nCompacted history.").await);

    let mut history = Vec::new();
    let mut compactions = Vec::new();
    let mut warnings = Vec::new();
    for turn in 1..=7 {
        if turn == 6 {
            agent
                .compact(&mut history, CompactionTrigger::Manual, None)
                .await
                .expect("manual compaction while automatic compaction is paused");
        }
        history.push(Message::user(format!("turn {turn}")));
        let events: Vec<_> = agent.run(history, RunOptions::default()).collect().await;
        for event in &events {
            match event {
                AgentEvent::Compacted {
                    trigger: CompactionTrigger::Auto,
                    ..
                } => compactions.push(turn),
                AgentEvent::CompactionWarning(_) => warnings.push(turn),
                _ => {}
            }
        }
        let Some(AgentEvent::Done { messages, .. }) = events.last() else {
            panic!("turn {turn} did not finish: {events:?}");
        };
        history = messages.clone();
    }

    assert_eq!(compactions, [2, 5, 7]);
    assert_eq!(warnings, [2, 5]);
    assert!(has_leading_compaction_summary(
        &wire.recorded_requests()[1].messages
    ));
}

#[tokio::test]
async fn resetting_context_ignores_usage_from_an_in_flight_run() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("old reply", 8_500, 50),
        text_turn("new reply"),
    ]));
    let mut agent = AgentTestBuilder::new(dir.path())
        .config(auto_compact_config(true, 80))
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_plugins(compactor_plugin("## Summary\nUnexpected compaction.").await);

    let old_run = agent.run(vec![Message::user("old turn")], RunOptions::default());
    agent.reset_context_fill();
    let old_events: Vec<_> = old_run.collect().await;
    assert!(matches!(old_events.last(), Some(AgentEvent::Done { .. })));

    let history = vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("next"),
    ];
    let events: Vec<_> = agent
        .run(history.clone(), RunOptions::default())
        .collect()
        .await;

    assert!(matches!(events.last(), Some(AgentEvent::Done { .. })));
    assert_eq!(wire.recorded_requests()[1].messages, history);
}

#[tokio::test]
async fn auto_compaction_persistence_failure_preserves_history_and_emits_compaction_failed() {
    let dir = tempdir().expect("create tempdir");
    let store = SessionSeed::new("s-persist-fail")
        .title("Persist fail")
        .messages([Message::user("first"), Message::assistant("first reply")])
        .into_shared_store();
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("second reply", 8_500, 50),
        text_turn("third reply"),
    ]));
    let agent = AgentTestBuilder::new(dir.path())
        .config(auto_compact_config(true, 80))
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_session(Arc::clone(&store), "s-persist-fail")
        .with_plugins(compactor_plugin("## Summary\nShould not install.").await);

    let history = vec![
        Message::user("first"),
        Message::assistant("first reply"),
        Message::user("second"),
    ];
    let first_events: Vec<_> = agent.run(history, RunOptions::default()).collect().await;
    let Some(AgentEvent::Done {
        messages: mut after_first,
        ..
    }) = first_events.last().cloned()
    else {
        panic!("first run did not finish: {first_events:?}");
    };

    // Delete the backing session so persisting the next auto-compaction fails.
    store
        .lock()
        .expect("lock store")
        .delete_session("s-persist-fail")
        .expect("delete session");

    after_first.push(Message::user("third"));
    let expected_request = after_first.clone();
    let second_events: Vec<_> = agent
        .run(after_first, RunOptions::default())
        .collect()
        .await;

    assert!(
        second_events
            .iter()
            .any(|event| matches!(event, AgentEvent::CompactionFailed { attempts: 1, .. })),
        "expected CompactionFailed event, got: {second_events:?}"
    );
    assert!(
        !second_events
            .iter()
            .any(|event| matches!(event, AgentEvent::Compacted { .. })),
        "persistence failure must not emit Compacted: {second_events:?}"
    );
    assert_eq!(wire.recorded_requests()[1].messages, expected_request);
    let Some(AgentEvent::Done { messages, .. }) = second_events.last() else {
        panic!("second run did not finish: {second_events:?}");
    };
    let mut expected_done = expected_request;
    expected_done.push(Message::assistant("third reply"));
    assert_eq!(messages, &expected_done);
}

#[tokio::test]
async fn missing_compactor_plugin_skips_auto_compaction_without_tripping_breaker() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("high usage", 8_500, 50),
        text_turn_with_usage("still high without compactor", 8_500, 50),
        text_turn("after compactor loaded"),
    ]));
    let mut agent = AgentTestBuilder::new(dir.path())
        .config(auto_compact_config(true, 80))
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build();

    let mut history = vec![Message::user("turn 1")];
    let first_events: Vec<_> = agent.run(history, RunOptions::default()).collect().await;
    let Some(AgentEvent::Done { messages, .. }) = first_events.last().cloned() else {
        panic!("turn 1 did not finish: {first_events:?}");
    };
    history = messages;

    history.push(Message::user("turn 2"));
    let second_events: Vec<_> = agent.run(history, RunOptions::default()).collect().await;
    assert!(
        !second_events
            .iter()
            .any(|event| matches!(event, AgentEvent::Compacted { .. })),
        "turn 2 must skip auto-compaction without a compactor plugin"
    );
    let Some(AgentEvent::Done { messages, .. }) = second_events.last().cloned() else {
        panic!("turn 2 did not finish: {second_events:?}");
    };
    history = messages;

    agent.set_plugins(Some(
        compactor_plugin("## Summary\nCompacted after plugin load.").await,
    ));
    history.push(Message::user("turn 3"));
    let third_events: Vec<_> = agent.run(history, RunOptions::default()).collect().await;

    assert!(
        third_events.iter().any(|event| matches!(
            event,
            AgentEvent::Compacted {
                trigger: CompactionTrigger::Auto,
                ..
            }
        )),
        "auto-compaction should run once a compactor plugin becomes available: {third_events:?}"
    );
    assert!(has_leading_compaction_summary(
        &wire.recorded_requests()[2].messages
    ));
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

fn low_usage_write_turn(path: &str) -> ScriptedTurn {
    events_turn([
        ResponseEvent::ToolCall {
            id: "low-1".into(),
            name: "write".into(),
            arguments: json!({ "path": path, "content": "ok\n" }),
            thought_signature: None,
            wire: None,
        },
        ResponseEvent::Usage(Usage {
            input_tokens: 1_000,
            output_tokens: 100,
            ..Usage::default()
        }),
        ResponseEvent::Done(StopReason::ToolUse),
    ])
}

async fn multi_epoch_compactor_plugin(steer_tx: SteeringSender) -> Arc<PluginManager> {
    let calls = Arc::new(AtomicUsize::new(0));
    let plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("multi-compactor")
        })
        .on_request("compaction/compact", move |_| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                steer_tx
                    .send("Second steering turn", SteeringMode::Queue)
                    .expect("queue second steering turn");
            }
            ScriptedReply::Result(json!({ "summary": format!("## Epoch {n} summary") }))
        })
        .connect()
        .await
        .expect("connect compactor"),
    );
    Arc::new(PluginManager::from_clients(vec![plugin]))
}

fn scripted_write_usage_turn(
    call_id: &str,
    path: &str,
    content: &str,
    input_tokens: u64,
) -> ScriptedTurn {
    events_turn([
        ResponseEvent::ToolCall {
            id: call_id.into(),
            name: "write".into(),
            arguments: json!({ "path": path, "content": content }),
            thought_signature: None,
            wire: None,
        },
        ResponseEvent::Usage(Usage {
            input_tokens,
            output_tokens: 100,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }),
        ResponseEvent::Done(StopReason::ToolUse),
    ])
}
