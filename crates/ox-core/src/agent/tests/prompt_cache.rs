use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use indoc::formatdoc;
use serde_json::{Value, json};
use tempfile::tempdir;

use super::super::{Agent, AgentConfig, AgentEvent, CancellationToken, RunOptions};
use super::{compactor_plugin, high_usage_write_turn, stub_file_tools_registry};
use crate::client::{Request, Wire, anthropic, google, openai};
use crate::compaction::{CompactionTrigger, SUMMARY_OPEN_TAG};
use crate::hooks::{HookEvent, HookRunner};
use crate::message::Message;
use crate::prompt::SystemPromptBuilder;
use crate::session::SessionStore;
use crate::skills::{Skill, SkillActivation, SkillMatchMode, SkillRegistry};
use crate::test_support::{
    AgentTestBuilder, ScriptedWire, StubTool, TEST_MODEL, command_hook, mock_hook_command,
    text_turn, tool_call_turn,
};
use crate::tools::LOAD_TOOL_SCHEMAS_NAME;

#[tokio::test]
async fn within_epoch_multi_turn_requests_keep_byte_stable_prefix_across_providers() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("notes.txt"), "initial notes").expect("write fixture");

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some(realistic_system_prompt());

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("c1", "read", json!({ "path": "notes.txt" })),
        tool_call_turn(
            "c2",
            "write",
            json!({ "path": "out.txt", "content": "updated" }),
        ),
        text_turn("All done."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools_with_deferred_echo())
        .config(cfg)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Read notes and write out.txt")],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);

    let serialized: Vec<[SerializedProviderRequest; 3]> =
        requests.iter().map(serialize_for_all_providers).collect();
    for provider_idx in 0..3 {
        let t1 = &serialized[0][provider_idx];
        let t2 = &serialized[1][provider_idx];
        let t3 = &serialized[2][provider_idx];

        assert_eq!(t1.system, t2.system, "{} system turn 1->2", t1.provider);
        assert_eq!(t2.system, t3.system, "{} system turn 2->3", t1.provider);
        assert_eq!(t1.tools, t2.tools, "{} tools turn 1->2", t1.provider);
        assert_eq!(t2.tools, t3.tools, "{} tools turn 2->3", t1.provider);
        assert_message_prefix_identical(t1, t2, "turn 1->2");
        assert_message_prefix_identical(t2, t3, "turn 2->3");
    }
}

#[tokio::test]
async fn deferred_tool_activation_updates_tools_once_and_keeps_system_byte_stable() {
    let dir = tempdir().expect("create tempdir");

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some(realistic_system_prompt());

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "c1",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["mcp__echo"] }),
        ),
        tool_call_turn("c2", "mcp__echo", json!({})),
        text_turn("Echo complete."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools_with_deferred_echo())
        .config(cfg)
        .build();

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Load and call mcp__echo")],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);

    let serialized: Vec<[SerializedProviderRequest; 3]> =
        requests.iter().map(serialize_for_all_providers).collect();
    for provider_idx in 0..3 {
        let t1 = &serialized[0][provider_idx];
        let t2 = &serialized[1][provider_idx];
        let t3 = &serialized[2][provider_idx];

        assert_eq!(t1.system, t2.system, "{} system turn 1->2", t1.provider);
        assert_eq!(t2.system, t3.system, "{} system turn 2->3", t1.provider);
        assert_ne!(
            t1.tools, t2.tools,
            "{} tools should change at turn 2 after load_tool_schemas",
            t1.provider
        );
        assert!(
            t2.tools.contains("mcp__echo"),
            "{} turn 2 tools should include activated deferred tool",
            t1.provider
        );
        assert_eq!(
            t2.tools, t3.tools,
            "{} tools should stabilize across turns 2->3",
            t1.provider
        );
    }
}

#[tokio::test]
async fn compaction_epoch_refreshes_system_and_stabilizes_new_epoch() {
    let dir = tempdir().expect("create tempdir");
    std::fs::write(dir.path().join("notes.txt"), "epoch 2 notes").expect("write fixture");

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some(realistic_system_prompt());
    cfg.context_window = Some(10_000);
    cfg.compaction.enabled = true;
    cfg.compaction.auto_compact_pct = 80;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;

    let plugins = compactor_plugin("## Goal\nEpoch 2 summary").await;
    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("out.txt"),
        tool_call_turn("c2", "read", json!({ "path": "notes.txt" })),
        text_turn("Epoch 2 done."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools_with_deferred_echo())
        .config(cfg)
        .build()
        .with_plugins(plugins)
        .with_system_refresher(Arc::new(|_| {
            (Some("epoch-2 refreshed system prompt".into()), None)
        }));

    let events: Vec<AgentEvent> = agent
        .run(
            vec![
                Message::user("earlier turn"),
                Message::assistant("earlier reply"),
                Message::user("write out.txt then read notes.txt"),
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
    assert_eq!(requests.len(), 3);

    let serialized: Vec<[SerializedProviderRequest; 3]> =
        requests.iter().map(serialize_for_all_providers).collect();
    for provider_idx in 0..3 {
        let epoch1 = &serialized[0][provider_idx];
        let epoch2_t1 = &serialized[1][provider_idx];
        let epoch2_t2 = &serialized[2][provider_idx];

        assert_ne!(
            epoch1.system, epoch2_t1.system,
            "{} system should refresh across compaction epoch",
            epoch1.provider
        );
        assert!(
            epoch2_t1.system.contains("epoch-2 refreshed system prompt"),
            "{} epoch 2 system missing refreshed text",
            epoch1.provider
        );
        assert!(
            epoch2_t1.messages[0].contains(SUMMARY_OPEN_TAG)
                && epoch2_t1.messages[0].contains("Epoch 2 summary"),
            "{} epoch 2 should open with <compaction-summary>",
            epoch1.provider
        );

        assert_eq!(
            epoch2_t1.system, epoch2_t2.system,
            "{} epoch 2 system should be byte-stable",
            epoch1.provider
        );
        assert_eq!(
            epoch2_t1.tools, epoch2_t2.tools,
            "{} epoch 2 tools should be byte-stable",
            epoch1.provider
        );
        assert_message_prefix_identical(epoch2_t1, epoch2_t2, "epoch 2 turn 1->2");
    }
}

#[tokio::test]
async fn deferred_tool_activation_preserves_eager_and_meta_prefix_with_uppercase_names() {
    let dir = tempdir().expect("create tempdir");
    let mut tools = stub_file_tools_registry();
    tools.register(Arc::new(
        StubTool::new("GitHub__list_issues")
            .with_description("List GitHub issues")
            .deferred()
            .read_only(),
    ));

    tools.register(Arc::new(
        StubTool::new("Aaa__search").deferred().read_only(),
    ));
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "c1",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["GitHub__list_issues"] }),
        ),
        tool_call_turn(
            "c2",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["Aaa__search"] }),
        ),
        tool_call_turn("c3", "GitHub__list_issues", json!({})),
        text_turn("Loaded."),
    ]));

    let agent = AgentTestBuilder::new(dir.path())
        .wire(wire.clone())
        .tools(tools)
        .build();
    run_prompt_and_expect_done(&agent, "Load tools").await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 4);
    let expected = [
        "read",
        "write",
        LOAD_TOOL_SCHEMAS_NAME,
        "GitHub__list_issues",
        "Aaa__search",
    ];
    for (req, count) in requests.iter().zip([3, 4, 5, 5]) {
        let names: Vec<_> = req.tools.iter().map(|spec| spec.name.as_str()).collect();
        assert_eq!(names, expected[..count]);
    }
}

#[tokio::test]
async fn multi_run_persists_deferred_tools_caches_session_start_and_pinned_skills_and_resets() {
    let dir = tempdir().expect("create tempdir");
    let counter_path = dir.path().join("session_start_count.txt");
    let skill_path = dir.path().join("pinned.md");
    write_pinned_skill(&skill_path, "PINNED_V1");

    let mut skills = SkillRegistry::new();
    skills.register(Skill {
        name: "pinned-guide".to_owned(),
        description: "Pinned guide".to_owned(),
        path: skill_path.clone(),
        activation: SkillActivation::OnDemand,
        user_invocable: true,
        on_files: Vec::new(),
        on_tools: Vec::new(),
        on_match: SkillMatchMode::Any,
    });

    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::SessionStart,
        None,
        mock_hook_command(&["count-start", &counter_path.to_string_lossy()]),
    )]);

    let mut tools = stub_file_tools_registry();
    tools.register(Arc::new(
        StubTool::new("GitHub__list_issues").deferred().read_only(),
    ));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "c1",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["GitHub__list_issues"] }),
        ),
        text_turn("Run 1 done."),
        text_turn("Run 2 done."),
        text_turn("Run 3 done."),
        text_turn("Run 4 done."),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some("Base system".to_owned());
    cfg.pinned_skills = vec!["pinned-guide".to_owned()];

    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open session store"),
    ));
    {
        let guard = store.lock().expect("lock store");
        guard
            .create_session("session-a", "A", TEST_MODEL, "/workspace")
            .expect("create session-a");
        guard
            .create_session("session-b", "B", TEST_MODEL, "/workspace")
            .expect("create session-b");
    }

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .config(cfg)
        .build()
        .with_hooks(hooks)
        .with_skills(Arc::new(skills))
        .with_session(Arc::clone(&store), "session-a");

    run_prompt_and_expect_done(&agent, "Prompt 1").await;
    assert!(active_deferred_tool_names(&agent).contains("GitHub__list_issues"));

    write_pinned_skill(&skill_path, "PINNED_V2");
    run_prompt_and_expect_done(&agent, "Prompt 2").await;

    agent.set_session(Arc::clone(&store), "session-b");
    assert!(active_deferred_tool_names(&agent).is_empty());
    run_prompt_and_expect_done(&agent, "Prompt 3").await;

    agent.clear_session();
    run_prompt_and_expect_done(&agent, "Prompt 4").await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 5);
    for req in &requests[..3] {
        assert_eq!(req.prompt_cache_key.as_deref(), Some("session-a"));
    }
    assert_eq!(requests[3].prompt_cache_key.as_deref(), Some("session-b"));
    assert_ne!(requests[4].prompt_cache_key.as_deref(), Some("session-b"));
    assert_eq!(requests[1].system, requests[2].system);
    assert_eq!(requests[1].tools, requests[2].tools);

    let run2_sys = requests[2].system.as_deref().expect("run 2 system");
    assert!(run2_sys.contains("START_1"));
    assert!(run2_sys.contains("PINNED_V1"));
    assert!(!run2_sys.contains("PINNED_V2"));

    let run3_sys = requests[3].system.as_deref().expect("run 3 system");
    assert!(run3_sys.contains("START_2"));
    assert!(run3_sys.contains("PINNED_V2"));
    assert!(
        !requests[3]
            .tools
            .iter()
            .any(|spec| spec.name == "GitHub__list_issues")
    );

    let run4_sys = requests[4].system.as_deref().expect("run 4 system");
    assert!(run4_sys.contains("START_3"));
}

#[tokio::test]
async fn ephemeral_prompt_cache_key_rotates_only_on_session_reset() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("first"),
        text_turn("second"),
        text_turn("third"),
    ]));
    let mut agent = AgentTestBuilder::new(dir.path()).wire(wire.clone()).build();

    run_prompt_and_expect_done(&agent, "First").await;
    agent.reset_context_fill();
    run_prompt_and_expect_done(&agent, "Second").await;
    agent.reset_session_state();
    run_prompt_and_expect_done(&agent, "Third").await;

    let requests = wire.recorded_requests();
    let keys: Vec<_> = requests
        .iter()
        .map(|req| req.prompt_cache_key.as_deref().expect("ephemeral key"))
        .collect();
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[1], keys[2]);
}

#[tokio::test]
async fn cancelled_and_rejected_prompts_do_not_lock_session_start_cache() {
    let dir = tempdir().expect("create tempdir");
    let counter_path = dir.path().join("start_count.txt");
    let gate_path = dir.path().join("allow_prompt.flag");

    let hooks = HookRunner::new(vec![
        command_hook(
            HookEvent::SessionStart,
            None,
            mock_hook_command(&["count-start", &counter_path.to_string_lossy()]),
        ),
        command_hook(
            HookEvent::UserPromptSubmit,
            None,
            mock_hook_command(&["require-file", &gate_path.to_string_lossy()]),
        ),
    ]);

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("Accepted prompt 2."),
        text_turn("Accepted prompt 3."),
        text_turn("After reset."),
    ]));

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .build()
        .with_hooks(hooks);

    let cancel = CancellationToken::new();
    cancel.cancel();
    _ = agent
        .run(
            vec![Message::user("Cancelled prompt")],
            RunOptions::default().with_cancel(cancel),
        )
        .collect::<Vec<_>>()
        .await;

    let run1: Vec<AgentEvent> = agent
        .run(vec![Message::user("Blocked prompt")], RunOptions::default())
        .collect()
        .await;
    assert!(
        run1.iter()
            .any(|ev| matches!(ev, AgentEvent::PromptRejected { .. }))
    );

    std::fs::write(&gate_path, "ok").expect("write gate flag");

    run_prompt_and_expect_done(&agent, "Allowed prompt 2").await;
    run_prompt_and_expect_done(&agent, "Allowed prompt 3").await;
    agent.reset_session_state();
    run_prompt_and_expect_done(&agent, "After reset").await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].system.as_deref().unwrap().contains("START_3"));
    let sys2 = requests[0].system.as_deref().expect("run 2 system");
    let sys3 = requests[1].system.as_deref().expect("run 3 system");
    assert!(
        sys2.contains("START_2"),
        "prompt 2 should re-run SessionStart after prompt 1 rejection, got: {sys2}"
    );
    assert_eq!(sys2, sys3, "prompt 3 should reuse cached START_2");
}

#[tokio::test]
async fn manual_compaction_prunes_active_deferred_tools_to_budget() {
    let dir = tempdir().expect("create tempdir");
    let large_desc = "x".repeat(3_500);
    let mut tools = stub_file_tools_registry();
    tools.register(Arc::new(
        StubTool::new("mcp__oldest")
            .with_description(large_desc.clone())
            .deferred()
            .read_only(),
    ));
    tools.register(Arc::new(
        StubTool::new("mcp__middle")
            .with_description(large_desc.clone())
            .deferred()
            .read_only(),
    ));
    tools.register(Arc::new(
        StubTool::new("mcp__newest")
            .with_description(large_desc)
            .deferred()
            .read_only(),
    ));

    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn(
            "c1",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["mcp__oldest"] }),
        ),
        tool_call_turn(
            "c2",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["mcp__middle"] }),
        ),
        tool_call_turn(
            "c3",
            LOAD_TOOL_SCHEMAS_NAME,
            json!({ "names": ["mcp__newest"] }),
        ),
        tool_call_turn("c4", "mcp__oldest", json!({})),
        text_turn("All loaded."),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.compaction.keep_recent_tokens = 1;

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(tools)
        .config(cfg)
        .build()
        .with_plugins(compactor_plugin("## Summary\nCompacted.").await);

    let events: Vec<AgentEvent> = agent
        .run(
            vec![Message::user("Load three large deferred tools")],
            RunOptions::default(),
        )
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. }))
    );

    let requests = wire.recorded_requests();
    let pre_compact_deferred: Vec<&str> = requests
        .last()
        .expect("recorded request")
        .tools
        .iter()
        .filter(|spec| spec.deferred)
        .map(|spec| spec.name.as_str())
        .collect();
    assert_eq!(
        pre_compact_deferred,
        vec!["mcp__oldest", "mcp__middle", "mcp__newest"],
        "re-invoking mcp__oldest must not reorder wire tool declarations before compaction"
    );

    let mut messages = vec![
        Message::user("turn 1"),
        Message::assistant("reply 1"),
        Message::user("turn 2"),
        Message::assistant("reply 2"),
    ];
    _ = agent
        .compact(&mut messages, CompactionTrigger::Manual, None)
        .await
        .expect("manual compaction should succeed");

    let post_compact_deferred: Vec<String> = agent
        .active_tool_specs()
        .0
        .into_iter()
        .filter(|spec| spec.deferred)
        .map(|spec| spec.name)
        .collect();
    assert_eq!(
        post_compact_deferred,
        vec!["mcp__oldest", "mcp__newest"],
        "compaction should evict least-recently-used mcp__middle and keep mcp__oldest and mcp__newest"
    );
}

#[tokio::test]
async fn manual_compaction_invalidates_pinned_skill_cache_for_next_run() {
    let dir = tempdir().expect("create tempdir");
    let skill_path = dir.path().join("pinned.md");
    write_pinned_skill(&skill_path, "PINNED_V1");

    let mut skills = SkillRegistry::new();
    skills.register(Skill {
        name: "pinned-guide".to_owned(),
        description: "Pinned guide".to_owned(),
        path: skill_path.clone(),
        activation: SkillActivation::OnDemand,
        user_invocable: true,
        on_files: Vec::new(),
        on_tools: Vec::new(),
        on_match: SkillMatchMode::Any,
    });

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("Run 1 done."),
        text_turn("Run 2 done."),
    ]));

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some("Base system".to_owned());
    cfg.pinned_skills = vec!["pinned-guide".to_owned()];
    cfg.compaction.keep_recent_tokens = 1;

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .config(cfg)
        .build()
        .with_skills(Arc::new(skills))
        .with_plugins(compactor_plugin("## Summary\nManual compaction.").await);

    run_prompt_and_expect_done(&agent, "First prompt").await;

    write_pinned_skill(&skill_path, "PINNED_V2");
    let mut messages = vec![
        Message::user("turn 1"),
        Message::assistant("reply 1"),
        Message::user("turn 2"),
        Message::assistant("reply 2"),
    ];
    _ = agent
        .compact(&mut messages, CompactionTrigger::Manual, None)
        .await
        .expect("manual compaction should succeed");

    run_prompt_and_expect_done(&agent, "Post-compaction prompt").await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    let before_sys = requests[0].system.as_deref().expect("before system");
    let after_sys = requests[1].system.as_deref().expect("after system");
    assert!(before_sys.contains("PINNED_V1"));
    assert!(after_sys.contains("PINNED_V2"), "got: {after_sys}");
    assert!(!after_sys.contains("PINNED_V1"), "got: {after_sys}");
}

#[tokio::test]
async fn auto_compaction_refreshes_pinned_skill_cache_for_new_epoch() {
    let dir = tempdir().expect("create tempdir");
    let skill_path = dir.path().join("pinned.md");
    write_pinned_skill(&skill_path, "PINNED_V1");

    let mut skills = SkillRegistry::new();
    skills.register(Skill {
        name: "pinned-guide".to_owned(),
        description: "Pinned guide".to_owned(),
        path: skill_path.clone(),
        activation: SkillActivation::OnDemand,
        user_invocable: true,
        on_files: Vec::new(),
        on_tools: Vec::new(),
        on_match: SkillMatchMode::Any,
    });

    let mut cfg = AgentConfig::new(TEST_MODEL);
    cfg.system = Some("Base system".to_owned());
    cfg.pinned_skills = vec!["pinned-guide".to_owned()];
    cfg.context_window = Some(10_000);
    cfg.compaction.enabled = true;
    cfg.compaction.auto_compact_pct = 80;
    cfg.compaction.reserve_tokens = 1_000;
    cfg.compaction.keep_recent_tokens = 0;

    let wire = Arc::new(ScriptedWire::from_turns([
        high_usage_write_turn("out.txt"),
        text_turn("Epoch 2 done."),
    ]));

    let skill_path_for_refresh = skill_path.clone();
    let agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire) as Arc<dyn Wire>)
        .tools(stub_file_tools_registry())
        .config(cfg)
        .build()
        .with_skills(Arc::new(skills))
        .with_plugins(compactor_plugin("## Summary\nAuto compaction.").await)
        .with_system_refresher(Arc::new(move |_| {
            write_pinned_skill(&skill_path_for_refresh, "PINNED_V2");
            (Some("Refreshed base system".into()), None)
        }));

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
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Compacted { .. }))
    );

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    let epoch1_sys = requests[0].system.as_deref().expect("epoch 1 system");
    let epoch2_sys = requests[1].system.as_deref().expect("epoch 2 system");
    assert!(epoch1_sys.contains("PINNED_V1"));
    assert!(epoch2_sys.contains("PINNED_V2"), "got: {epoch2_sys}");
    assert!(!epoch2_sys.contains("PINNED_V1"), "got: {epoch2_sys}");
}

#[derive(Debug)]
struct SerializedProviderRequest {
    provider: &'static str,
    system: String,
    tools: String,
    messages: Vec<String>,
}

fn serialize_for_all_providers(req: &Request) -> [SerializedProviderRequest; 3] {
    [
        parse_provider_request(
            "openai",
            &openai::serialize_request_json(req).expect("serialize openai request"),
            "instructions",
            "tools",
            "input",
        ),
        parse_provider_request(
            "anthropic",
            &anthropic::serialize_request_json(req).expect("serialize anthropic request"),
            "system",
            "tools",
            "messages",
        ),
        parse_provider_request(
            "google",
            &google::serialize_request_json(req).expect("serialize google request"),
            "systemInstruction",
            "tools",
            "contents",
        ),
    ]
}

fn parse_provider_request(
    provider: &'static str,
    raw_json: &str,
    system_key: &str,
    tools_key: &str,
    messages_key: &str,
) -> SerializedProviderRequest {
    let value: Value = serde_json::from_str(raw_json).expect("parse serialized wire JSON");
    let system = serde_json::to_string(&value[system_key]).expect("serialize system field");
    let tools = serde_json::to_string(&value[tools_key]).expect("serialize tools field");
    let messages = value[messages_key]
        .as_array()
        .expect("messages field should be an array")
        .iter()
        .map(|item| serde_json::to_string(item).expect("serialize message item"))
        .collect();

    SerializedProviderRequest {
        provider,
        system,
        tools,
        messages,
    }
}

fn assert_message_prefix_identical(
    prev: &SerializedProviderRequest,
    next: &SerializedProviderRequest,
    context: &str,
) {
    assert!(
        next.messages.len() > prev.messages.len(),
        "{} ({context}): expected message list to grow ({} -> {})",
        prev.provider,
        prev.messages.len(),
        next.messages.len(),
    );
    assert_eq!(
        &next.messages[..prev.messages.len()],
        prev.messages.as_slice(),
        "{} ({context}): message prefix drifted across turns",
        prev.provider,
    );
}

fn realistic_system_prompt() -> String {
    SystemPromptBuilder::new()
        .with_section("base", "You are a concise coding assistant.")
        .with_section("instructions", "Follow workspace AGENTS.md rules strictly.")
        .with_section(
            "skills",
            r#"<available-skills><skill name="rust">Use Result.</skill></available-skills>"#,
        )
        .with_section(
            "mcp",
            r#"<deferred-tools><tool name="mcp__echo" description="Echo text" /></deferred-tools>"#,
        )
        .render()
}

fn tools_with_deferred_echo() -> crate::tools::ToolRegistry {
    let mut registry = stub_file_tools_registry();
    registry.register(Arc::new(
        StubTool::new("mcp__echo")
            .with_description("Echo text back")
            .deferred(),
    ));
    registry
}

async fn run_prompt_and_expect_done(agent: &Agent, prompt: &str) {
    let events: Vec<AgentEvent> = agent
        .run(vec![Message::user(prompt)], RunOptions::default())
        .collect()
        .await;
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Done { .. })),
        "prompt `{prompt}` should finish with Done"
    );
}

fn write_pinned_skill(path: &std::path::Path, body: &str) {
    std::fs::write(
        path,
        formatdoc! {"
            ---
            name: pinned-guide
            description: Pinned guide
            ---
            {body}
        "},
    )
    .expect("write pinned skill");
}

fn active_deferred_tool_names(agent: &Agent) -> BTreeSet<String> {
    agent
        .active_tool_specs()
        .0
        .into_iter()
        .filter(|spec| spec.deferred)
        .map(|spec| spec.name)
        .collect()
}
