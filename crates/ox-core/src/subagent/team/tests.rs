use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;
use indoc::indoc;
use ox_sys::sync::lock_unpoisoned;
use serde_json::json;
use tempfile::tempdir;

use super::*;
use crate::agent::{Agent, AgentConfig};
use crate::catalog::ModelCatalog;
use crate::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use crate::message::ContentBlock;
use crate::permissions::SessionMode;
use crate::plugin::{PluginManager, PluginManifest};
use crate::session::{SessionArchiveFilter, SessionStore, with_session_store};
use crate::subagent::tests::test_target;
use crate::subagent::{ConfigModelResolver, ModelResolution, SpawnContext};
use crate::test_support::{
    RoutingWire, ScriptedPlugin, ScriptedReply, ScriptedTurn, ScriptedWire, StubTool, TEST_MODEL,
    TEST_MODEL_ALT, command_hook, error_turn, events_turn, find_tool_result, mock_hook_command,
    test_manifest, text_turn_with_usage, tool_call_turn,
};
use crate::tools::{LOAD_TOOL_SCHEMAS_NAME, ToolContext, ToolRegistry};

#[tokio::test]
async fn teammates_exchange_messages_and_wake_idle_peer() {
    let dir = tempdir().unwrap();

    let wire = Arc::new(RoutingWire::new(BTreeMap::from([
        (
            "bob".to_owned(),
            vec![
                text_turn_with_usage("bob standing by", 4, 2),
                tool_call_turn(
                    "bob_reply",
                    SEND_MESSAGE_TOOL_NAME,
                    json!({ "to": "alice", "body": "pong from bob" }),
                ),
                text_turn_with_usage("bob sent pong", 6, 3),
            ],
        ),
        (
            "alice".to_owned(),
            vec![
                tool_call_turn("alice_list", LIST_PEERS_TOOL_NAME, json!({})),
                tool_call_turn(
                    "alice_ping",
                    SEND_MESSAGE_TOOL_NAME,
                    json!({ "to": "bob", "body": "ping from alice" }),
                ),
                text_turn_with_usage("alice sent ping", 6, 3),
                text_turn_with_usage("alice received pong", 6, 3),
            ],
        ),
    ])));

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_mode_handle(Arc::new(std::sync::RwLock::new(SessionMode::Yolo)));
    let team = TeamHandle::new(spawner);

    let mut bob_spec = SpawnSpec::new("wait for tasks", dir.path());
    bob_spec.system_prompt = Some("bob".to_owned());
    spawn_teammate(&team, "bob", bob_spec).await.unwrap();

    let bob_idle = wait_for_snapshot(&team, "bob", |s| {
        s.state == TeammateState::Waiting && s.turns == 1
    })
    .await;
    assert_eq!(bob_idle.turns, 1);

    let mut alice_spec = SpawnSpec::new("coordinate with bob", dir.path());
    alice_spec.system_prompt = Some("alice".to_owned());
    spawn_teammate(&team, "alice", alice_spec).await.unwrap();

    let bob_done = wait_for_snapshot(&team, "bob", |s| {
        s.state == TeammateState::Waiting && s.turns == 3
    })
    .await;
    assert_eq!(bob_done.turns, 3);

    let alice_done = wait_for_snapshot(&team, "alice", |s| {
        s.state == TeammateState::Waiting && s.turns == 4
    })
    .await;
    assert_eq!(alice_done.turns, 4);

    let bob_requests = wire.recorded_for("bob");
    assert_eq!(bob_requests.len(), 3);
    assert!(
        bob_requests[1]
            .messages
            .iter()
            .any(|m| message_text(m).contains("[Message from alice]: ping from alice"))
    );

    let alice_requests = wire.recorded_for("alice");
    assert_eq!(alice_requests.len(), 4);
    assert!(
        alice_requests[3]
            .messages
            .iter()
            .any(|m| message_text(m).contains("[Message from bob]: pong from bob"))
    );

    let mailbox = Arc::clone(team.mailbox());
    let final_snapshots = team.shutdown_all().await;
    assert_eq!(final_snapshots.len(), 2);
    assert_eq!(final_snapshots[0].name, "alice");
    assert_eq!(final_snapshots[0].state, TeammateState::Completed);
    assert_eq!(final_snapshots[1].name, "bob");
    assert_eq!(final_snapshots[1].state, TeammateState::Completed);
    assert_eq!(mailbox.list_peers(), Vec::<String>::new());
}

#[tokio::test]
async fn external_mailbox_send_wakes_waiting_teammate_with_injected_tools() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("ready", 4, 2),
        text_turn_with_usage("handled follow-up", 6, 3),
    ]));

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_mode_handle(Arc::new(std::sync::RwLock::new(SessionMode::Yolo)));
    let team = TeamHandle::new(spawner);

    let mut spec = SpawnSpec::new("start worker", dir.path());
    spec.allowed_tools = Some(Vec::new());
    spawn_teammate(&team, "worker", spec).await.unwrap();

    _ = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 1
    })
    .await;

    team.mailbox()
        .send("coordinator", "worker", "second task")
        .unwrap();

    _ = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 2
    })
    .await;

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 2);
    let tool_names: Vec<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(tool_names.contains(&SEND_MESSAGE_TOOL_NAME));
    assert!(tool_names.contains(&LIST_PEERS_TOOL_NAME));
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|m| message_text(m).contains("[Message from coordinator]: second task"))
    );

    let final_snapshots = team.shutdown_all().await;
    assert_eq!(final_snapshots.len(), 1);
    assert_eq!(final_snapshots[0].state, TeammateState::Completed);
    assert_eq!(final_snapshots[0].turns, 2);
}

#[tokio::test]
async fn persistent_teammate_keeps_its_prompt_and_follows_model_switches_on_wake() {
    let dir = tempdir().unwrap();
    for (context, heading) in [
        (SpawnContext::Fresh, "## Deferred Tools"),
        (
            SpawnContext::Fork(vec![Message::user("prior")]),
            "## Tool Restrictions",
        ),
    ] {
        let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
            "ready", 4, 2,
        )]));
        let switched = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
            "done", 6, 3,
        )]));
        let initial_wire: Arc<dyn Wire> = wire.clone();
        let next_wire: Arc<dyn Wire> = switched.clone();
        let resolver = Arc::new(ConfigModelResolver::new(
            Arc::clone(&initial_wire),
            None,
            test_target(
                &initial_wire,
                TEST_MODEL,
                "openai",
                ModelResolution::Inherited,
            ),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            ModelCatalog::default(),
        ));
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubTool::new("search").deferred().read_only()));
        tools.register(Arc::new(StubTool::new("write")));
        let lookup = Arc::new(StubTool::new("lookup").read_only());
        lookup.set_available(false);
        tools.register(lookup.clone());
        let team = TeamHandle::new(
            AgentSpawner::new(initial_wire, Arc::new(tools), TEST_MODEL)
                .with_model_resolver(resolver.clone()),
        );
        let mut spec = SpawnSpec::new("start worker", dir.path());
        spec.context = context;
        spec.read_only = true;
        spawn_teammate(&team, "worker", spec).await.unwrap();

        _ = wait_for_snapshot(&team, "worker", |s| {
            s.state == TeammateState::Waiting && s.turns == 1
        })
        .await;
        lookup.set_available(true);
        resolver.set_default_target(
            test_target(
                &next_wire,
                TEST_MODEL_ALT,
                "anthropic",
                ModelResolution::Inherited,
            ),
            None,
        );
        team.mailbox()
            .send("coordinator", "worker", "follow up")
            .unwrap();
        let snapshot = wait_for_snapshot(&team, "worker", |s| {
            s.state == TeammateState::Waiting && s.turns == 2
        })
        .await;

        let initial = &wire.recorded_requests()[0];
        let next = &switched.recorded_requests()[0];
        assert_eq!(initial.model, TEST_MODEL);
        assert_eq!(next.model, TEST_MODEL_ALT);
        assert_eq!(snapshot.model, TEST_MODEL_ALT);
        assert!(!initial.tools.iter().any(|tool| tool.name == "lookup"));
        assert!(next.tools.iter().any(|tool| tool.name == "lookup"));
        assert!(!next.tools.iter().any(|tool| tool.name == "write"));
        assert!(initial.system.as_deref().unwrap().contains(heading));
        assert_eq!(initial.system, next.system);
        _ = team.shutdown_all().await;
    }
}

#[tokio::test]
async fn teammate_wake_preserves_session_start_and_active_schemas() {
    let dir = tempdir().unwrap();
    let counter = dir.path().join("starts");
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::SessionStart,
        None,
        mock_hook_command(&["count-start", &counter.to_string_lossy()]),
    )]);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("search").deferred().read_only()));
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("load", LOAD_TOOL_SCHEMAS_NAME, json!({"names": ["search"]})),
        text_turn_with_usage("ready", 2, 1),
        text_turn_with_usage("done", 2, 1),
        text_turn_with_usage("sibling", 2, 1),
    ]));
    let team = TeamHandle::new(
        AgentSpawner::new(wire.clone(), Arc::new(tools), TEST_MODEL).with_hooks(hooks),
    );
    spawn_teammate(&team, "worker", SpawnSpec::new("start", dir.path()))
        .await
        .unwrap();
    _ = wait_for_snapshot(&team, "worker", |s| s.state == TeammateState::Waiting).await;
    team.mailbox()
        .send("coordinator", "worker", "follow up")
        .unwrap();
    _ = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 3
    })
    .await;
    spawn_teammate(&team, "peer", SpawnSpec::new("start", dir.path()))
        .await
        .unwrap();
    _ = wait_for_snapshot(&team, "peer", |s| s.state == TeammateState::Waiting).await;
    let requests = wire.recorded_requests();
    let [_, loaded, wake, peer] = requests.as_slice() else {
        panic!("expected four requests");
    };
    assert!(wake.system.as_deref().unwrap().contains("START_1"));
    assert_eq!(wake.prompt_cache_key, loaded.prompt_cache_key);
    assert!(wake.tools.iter().any(|spec| spec.name == "search"));
    assert_ne!(peer.prompt_cache_key, wake.prompt_cache_key);
    assert!(peer.system.as_deref().unwrap().contains("START_2"));
    assert!(!peer.tools.iter().any(|spec| spec.name == "search"));
    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn spawn_teammate_rejects_invalid_and_duplicate_names() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage("ok", 2, 1)]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(spawner);

    assert_eq!(
        spawn_teammate(&team, "   ", SpawnSpec::new("hi", dir.path())).await,
        Err(SpawnError::InvalidTeammateName("   ".to_owned()))
    );
    assert_eq!(
        spawn_teammate(&team, ROOT_PEER_ID, SpawnSpec::new("hi", dir.path())).await,
        Err(SpawnError::InvalidTeammateName(ROOT_PEER_ID.to_owned()))
    );
    assert_eq!(
        spawn_teammate(&team, "*", SpawnSpec::new("hi", dir.path())).await,
        Err(SpawnError::InvalidTeammateName("*".to_owned()))
    );
    assert_eq!(
        spawn_teammate(&team, "session:abc123", SpawnSpec::new("hi", dir.path())).await,
        Err(SpawnError::InvalidTeammateName("session:abc123".to_owned()))
    );

    spawn_teammate(&team, "alice", SpawnSpec::new("hi", dir.path()))
        .await
        .unwrap();
    assert_eq!(
        spawn_teammate(&team, "alice", SpawnSpec::new("hi again", dir.path())).await,
        Err(SpawnError::DuplicateTeammate("alice".to_owned()))
    );

    let final_snapshots = team.shutdown_all().await;
    assert_eq!(final_snapshots.len(), 1);
    assert_eq!(final_snapshots[0].name, "alice");
}

#[tokio::test]
async fn teammate_wire_error_transitions_to_failed_and_unregisters() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([error_turn(
        ClientError::HttpStatus {
            status: 500,
            body: "wire boom".to_owned(),
        },
    )]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(spawner);

    spawn_teammate(&team, "worker", SpawnSpec::new("run", dir.path()))
        .await
        .unwrap();

    let failed = wait_for_snapshot(&team, "worker", |s| {
        matches!(s.state, TeammateState::Failed(_))
    })
    .await;
    assert!(matches!(
        &failed.state,
        TeammateState::Failed(msg) if msg.contains("wire boom")
    ));
    assert_eq!(team.mailbox().list_peers(), Vec::<String>::new());

    let final_snapshots = team.shutdown_all().await;
    assert_eq!(final_snapshots, vec![failed]);
}

#[tokio::test]
async fn mid_turn_steering_deduplicates_without_losing_follow_up_mail() {
    let dir = tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let wire = Arc::new(GatedWire::new(
        [
            text_turn_with_usage("turn 1 done", 4, 2),
            text_turn_with_usage("handled mid-turn", 6, 3),
            text_turn_with_usage("handled after idle", 6, 3),
        ],
        Arc::clone(&entered),
        Arc::clone(&release),
    ));

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_mode_handle(Arc::new(std::sync::RwLock::new(SessionMode::Yolo)));
    let team = TeamHandle::new(spawner);

    spawn_teammate(&team, "worker", SpawnSpec::new("start task", dir.path()))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("turn 1 should start");

    team.mailbox()
        .send("lead", "worker", "mid-turn steering")
        .unwrap();
    release.notify_one();

    let after_steering = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 2
    })
    .await;
    assert_eq!(after_steering.turns, 2);
    assert_eq!(wire.recorded_requests().len(), 2);

    team.mailbox().send("lead", "worker", "after idle").unwrap();

    let after_wake_up = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 3
    })
    .await;
    assert_eq!(after_wake_up.turns, 3);

    let requests = wire.recorded_requests();
    assert_eq!(requests.len(), 3);
    let mid_turn_occurrences = requests[2]
        .messages
        .iter()
        .filter(|m| message_text(m).contains("[Message from lead]: mid-turn steering"))
        .count();
    assert_eq!(mid_turn_occurrences, 1);
    assert!(
        requests[2]
            .messages
            .iter()
            .any(|m| message_text(m).contains("[Message from lead]: after idle"))
    );

    let final_snapshots = team.shutdown_all().await;
    assert_eq!(final_snapshots.len(), 1);
    assert_eq!(final_snapshots[0].state, TeammateState::Completed);
    assert_eq!(final_snapshots[0].turns, 3);
}

#[tokio::test]
async fn persistent_teammate_persists_new_session_and_attaches_across_wake_ups() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("first reply", 4, 2),
        text_turn_with_usage("second reply", 6, 3),
    ]));

    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let team = TeamHandle::new(spawner);

    let mut spec = SpawnSpec::new("initial prompt", dir.path());
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: None,
        title: Some("worker session".to_owned()),
    };
    spawn_teammate(&team, "worker", spec).await.unwrap();

    let first_idle = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 1
    })
    .await;
    let session_id = first_idle
        .session_id
        .clone()
        .expect("PersistNew teammate should record session_id");

    team.mailbox()
        .send("lead", "worker", "follow-up task")
        .unwrap();

    let second_idle = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 2
    })
    .await;
    assert_eq!(second_idle.session_id.as_deref(), Some(session_id.as_str()));

    let final_snapshots = team.shutdown_all().await;
    assert_eq!(final_snapshots.len(), 1);
    assert_eq!(final_snapshots[0].state, TeammateState::Completed);
    assert_eq!(
        final_snapshots[0].session_id.as_deref(),
        Some(session_id.as_str())
    );

    let store = lock_unpoisoned(&store);
    let sessions = store
        .list_sessions(crate::session::SessionArchiveFilter::Active)
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, session_id);

    let stored = store.load_messages(&session_id).unwrap();
    let texts: Vec<String> = stored.iter().map(|m| message_text(&m.message)).collect();
    assert_eq!(
        texts,
        vec![
            "initial prompt",
            "first reply",
            "[Message from lead]: follow-up task",
            "second reply",
        ]
    );
}

#[tokio::test]
async fn oneshot_agent_auto_names_notifies_peer_streams_events_and_fires_subagent_stop() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("subagent_stopped.txt");
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "audit complete",
        8,
        4,
    )]));
    let hooks = HookRunner::new(vec![HookConfig {
        event: HookEvent::SubagentStop,
        matchers: Vec::new(),
        command: mock_hook_command(&["capture", &marker.to_string_lossy()]),
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }]);
    let mut spawner =
        AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL).with_hooks(hooks);
    spawner.session_id = Some("team-session-99".to_owned());

    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, root_tx);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let team = TeamHandle::with_mailbox(spawner, Arc::clone(&mailbox)).with_event_sender(event_tx);

    let name = team
        .spawn_agent(
            TeamSpawnOptions {
                name: None,
                description: Some("audit crate".to_owned()),
                notify_peer: Some(ROOT_PEER_ID.to_owned()),
                spawner_override: None,
            },
            SpawnSpec::new("run audit", dir.path()),
        )
        .await
        .unwrap();
    assert_eq!(name, "agent-1");

    let completed = wait_for_snapshot(&team, &name, |s| s.state == TeammateState::Completed).await;
    assert_eq!(completed.description, "audit crate");
    assert_eq!(completed.lifecycle, SpawnLifecycle::OneShot);
    assert_eq!(completed.turns, 1);
    assert!(!team.has_active_oneshot());
    assert_eq!(mailbox.list_peers(), vec![ROOT_PEER_ID.to_owned()]);

    let inbox = mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].from, name);
    assert!(inbox[0].body.contains("audit complete"));
    assert_eq!(
        inbox[0].notification,
        Some(crate::message::BackgroundNotification::Subagent(
            crate::message::SubagentNotification {
                agent_name: name.clone(),
                description: "audit crate".to_owned(),
                status: crate::message::SubagentNotificationStatus::Completed,
                summary: "audit complete".to_owned(),
                detail: "audit complete".to_owned(),
            }
        ))
    );

    _ = team.shutdown_all().await;

    let mut events = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        events.push(event);
    }
    assert!(matches!(
        events.first(),
        Some(TeamEvent::Spawned(snap)) if snap.name == name && snap.description == "audit crate"
    ));
    assert!(events.iter().any(|e| matches!(
        e,
        TeamEvent::AgentEvent { name: n, event: AgentEvent::TextDelta(delta) }
            if n == &name && delta == "audit complete"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TeamEvent::StateChanged { name: n, state: TeammateState::Completed, turns: 1, .. }
            if n == &name
    )));

    let recorded = std::fs::read_to_string(&marker).expect("SubagentStop hook should run");
    assert!(recorded.contains(r#""SubagentStop""#));
    assert!(recorded.contains(r#""last_assistant_message":"audit complete""#));
    assert!(recorded.contains(r#""session_id":"team-session-99""#));
}

#[tokio::test]
async fn cancel_agent_cancels_single_agent_without_stopping_siblings_and_set_spawner_updates() {
    let dir = tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gated_wire = Arc::new(GatedWire::new(
        [text_turn_with_usage("never finishes", 2, 1)],
        Arc::clone(&entered),
        Arc::clone(&release),
    ));
    let initial_spawner = AgentSpawner::new(gated_wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(initial_spawner);

    let name = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("slow".to_owned()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("long job", dir.path()),
        )
        .await
        .unwrap();
    assert_eq!(name, "slow");
    assert!(team.has_active_oneshot());

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("slow agent should start");

    let replacement_wire = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("sibling ready", 4, 2),
        text_turn_with_usage("sibling follow-up", 4, 2),
    ]));
    team.set_spawner(AgentSpawner::new(
        replacement_wire,
        Arc::new(ToolRegistry::new()),
        TEST_MODEL,
    ));
    spawn_teammate(&team, "sibling", SpawnSpec::new("stay alive", dir.path()))
        .await
        .unwrap();
    _ = wait_for_snapshot(&team, "sibling", |s| {
        s.state == TeammateState::Waiting && s.turns == 1
    })
    .await;

    assert!(team.cancel_agent("slow"));
    assert!(!team.cancel_agent("slow"));
    assert!(!team.cancel_agent("unknown"));

    let cancelled = wait_for_snapshot(&team, "slow", |s| s.state == TeammateState::Cancelled).await;
    assert_eq!(cancelled.state, TeammateState::Cancelled);
    assert!(!team.has_active_oneshot());

    team.mailbox()
        .send("lead", "sibling", "still here?")
        .unwrap();
    let sibling = wait_for_snapshot(&team, "sibling", |s| {
        s.state == TeammateState::Waiting && s.turns == 2
    })
    .await;
    assert_eq!(sibling.turns, 2);

    let final_snapshots = team.shutdown_all().await;
    assert_eq!(final_snapshots.len(), 2);
    assert_eq!(final_snapshots[0].name, "sibling");
    assert_eq!(final_snapshots[0].state, TeammateState::Completed);
    assert_eq!(final_snapshots[1].name, "slow");
    assert_eq!(final_snapshots[1].state, TeammateState::Cancelled);
}

#[tokio::test]
async fn persistent_read_only_and_plan_mode_teammates_retain_send_message() {
    let dir = tempdir().expect("create tempdir");

    for (label, read_only, session_mode) in [
        ("read_only", true, SessionMode::Auto),
        ("plan_mode", false, SessionMode::Plan),
    ] {
        let wire = Arc::new(ScriptedWire::from_turns([
            tool_call_turn(
                "send_1",
                SEND_MESSAGE_TOOL_NAME,
                json!({ "to": "lead", "body": format!("report from {label}") }),
            ),
            text_turn_with_usage("done", 4, 2),
        ]));

        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(StubTool::new("write_file")));
        let mode_handle = Arc::new(std::sync::RwLock::new(session_mode));
        let spawner = AgentSpawner::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(tools),
            TEST_MODEL,
        )
        .with_session_mode_handle(mode_handle)
        .with_permission_handler(Arc::new(AllowAllPermissions));
        let team = TeamHandle::new(spawner);

        let (lead_tx, _lead_rx) = crate::agent::steering_channel();
        _ = team.mailbox().register("lead", lead_tx);

        let mut spec = SpawnSpec::new("inspect and report", dir.path());
        spec.lifecycle = SpawnLifecycle::Persistent;
        spec.read_only = read_only;
        spec.allowed_tools = Some(vec!["write_file".into()]);

        _ = team
            .spawn_agent(
                TeamSpawnOptions {
                    name: Some("reviewer".into()),
                    ..TeamSpawnOptions::default()
                },
                spec,
            )
            .await
            .expect("spawn persistent teammate");

        let snap = wait_for_snapshot(&team, "reviewer", |s| {
            s.state == TeammateState::Waiting && s.turns == 2
        })
        .await;
        assert_eq!(snap.turns, 2, "case `{label}`");

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2, "case `{label}`");
        let tool_names: Vec<&str> = requests[0]
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert!(
            tool_names.contains(&SEND_MESSAGE_TOOL_NAME),
            "case `{label}` must expose send_message, got {tool_names:?}"
        );
        assert!(
            tool_names.contains(&LIST_PEERS_TOOL_NAME),
            "case `{label}` must expose list_peers, got {tool_names:?}"
        );
        assert!(
            !tool_names.contains(&"write_file"),
            "case `{label}` must still filter mutating tools, got {tool_names:?}"
        );

        let inbox = team.mailbox().drain_inbox("lead");
        assert_eq!(inbox.len(), 1, "case `{label}` must deliver peer message");
        assert_eq!(inbox[0].body, format!("report from {label}"));

        _ = team.shutdown_all().await;
    }
}

#[tokio::test]
async fn persistent_teammate_spawned_in_plan_mode_regains_mutating_tools_after_exit() {
    let dir = tempdir().expect("create tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([
        tool_call_turn("w1", "write_file", json!({})),
        text_turn_with_usage("blocked in plan", 4, 2),
        tool_call_turn("w2", "write_file", json!({})),
        text_turn_with_usage("wrote after exit", 4, 2),
    ]));

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("read_file").read_only()));
    tools.register(Arc::new(StubTool::new("write_file")));
    tools.register(Arc::new(StubTool::new("edit").deferred()));
    let lookup = Arc::new(StubTool::new("lookup").read_only().deferred());
    lookup.set_available(false);
    tools.register(lookup.clone());
    let mode_handle = Arc::new(std::sync::RwLock::new(SessionMode::Plan));
    let spawner = AgentSpawner::new(
        Arc::clone(&wire) as Arc<dyn Wire>,
        Arc::new(tools),
        TEST_MODEL,
    )
    .with_session_mode_handle(Arc::clone(&mode_handle))
    .with_permission_handler(Arc::new(AllowAllPermissions));
    let team = TeamHandle::new(spawner);

    let spec = SpawnSpec::new("attempt write in plan", dir.path());
    spawn_teammate(&team, "worker", spec)
        .await
        .expect("spawn persistent teammate");

    let snap = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 2
    })
    .await;
    assert_eq!(snap.turns, 2);

    let requests_in_plan = wire.recorded_requests();
    assert_eq!(requests_in_plan.len(), 2);
    assert!(
        !requests_in_plan[0]
            .system
            .as_deref()
            .unwrap()
            .contains("## Deferred Tools")
    );
    assert!(
        !requests_in_plan[0]
            .tools
            .iter()
            .any(|tool| tool.name == LOAD_TOOL_SCHEMAS_NAME)
    );
    assert!(
        !requests_in_plan[0]
            .tools
            .iter()
            .any(|spec| spec.name == "write_file"),
        "write_file must be hidden while in Plan mode"
    );
    let plan_tool_error = find_tool_result(&requests_in_plan[1], "w1").map(|(_, err)| err);
    assert_eq!(
        plan_tool_error,
        Some(true),
        "write_file must be blocked in Plan mode"
    );

    lookup.set_available(true);
    *mode_handle.write().expect("lock session mode") = SessionMode::Manual;
    team.mailbox()
        .send("lead", "worker", "plan approved, write now")
        .expect("wake teammate");

    let snap_after = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 4
    })
    .await;
    assert_eq!(snap_after.turns, 4);

    let requests_after = wire.recorded_requests();
    assert_eq!(requests_after.len(), 4);
    let catalog = requests_after[2].system.as_deref().unwrap();
    assert!(catalog.contains("- `edit`"));
    assert!(catalog.contains("- `lookup`"));
    assert!(
        requests_after[2]
            .tools
            .iter()
            .any(|tool| tool.name == LOAD_TOOL_SCHEMAS_NAME)
    );
    assert!(
        requests_after[2]
            .tools
            .iter()
            .any(|spec| spec.name == "write_file"),
        "write_file must be exposed after exiting Plan mode"
    );
    let post_plan_error = find_tool_result(&requests_after[3], "w2").map(|(_, err)| err);
    assert_eq!(
        post_plan_error,
        Some(false),
        "write_file must succeed after exiting Plan mode"
    );

    _ = team.shutdown_all().await;
}

async fn spawn_teammate(
    team: &TeamHandle,
    name: impl Into<String>,
    mut spec: SpawnSpec,
) -> Result<(), SpawnError> {
    spec.lifecycle = SpawnLifecycle::Persistent;
    _ = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some(name.into()),
                ..TeamSpawnOptions::default()
            },
            spec,
        )
        .await?;
    Ok(())
}

struct AllowAllPermissions;

#[async_trait]
impl crate::agent::PermissionHandler for AllowAllPermissions {
    async fn check(
        &self,
        _request: &crate::permissions::PermissionRequest<'_>,
    ) -> crate::hooks::PermissionDecision {
        crate::hooks::PermissionDecision::Allow
    }
}

pub(in crate::subagent) async fn wait_for_snapshot(
    team: &TeamHandle,
    name: &str,
    predicate: impl Fn(&TeammateSnapshot) -> bool,
) -> TeammateSnapshot {
    let mut rx = team.subscribe_state();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            _ = *rx.borrow_and_update();
            if let Some(snapshot) = team.snapshots().into_iter().find(|s| s.name == name)
                && predicate(&snapshot)
            {
                return snapshot;
            }
            assert!(
                rx.changed().await.is_ok(),
                "team state channel closed while waiting for teammate `{name}`"
            );
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for teammate `{name}` snapshot condition"))
}

/// Scripted wire that pauses the first turn until released so tests can inject mid-turn mail
/// deterministically.
struct GatedWire {
    turns: Mutex<VecDeque<ScriptedTurn>>,
    requests: Mutex<Vec<Request>>,
    first_turn_entered: Arc<Notify>,
    release_first_turn: Arc<Notify>,
}

impl GatedWire {
    fn new(
        turns: impl IntoIterator<Item = ScriptedTurn>,
        first_turn_entered: Arc<Notify>,
        release_first_turn: Arc<Notify>,
    ) -> Self {
        Self {
            turns: Mutex::new(turns.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
            first_turn_entered,
            release_first_turn,
        }
    }

    fn recorded_requests(&self) -> Vec<Request> {
        lock_unpoisoned(&self.requests).clone()
    }
}

#[async_trait]
impl Wire for GatedWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let turn_index = {
            let mut requests = lock_unpoisoned(&self.requests);
            requests.push(req);
            requests.len()
        };

        if turn_index == 1 {
            self.first_turn_entered.notify_one();
            self.release_first_turn.notified().await;
        }

        let turn = lock_unpoisoned(&self.turns)
            .pop_front()
            .expect("GatedWire ran out of turns");
        turn.map(|events| Box::pin(stream::iter(events)) as EventStream)
    }
}

fn message_text(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn teammate_snapshot_populates_model_display_name_and_falls_back_to_model_id() {
    let dir = tempdir().unwrap();
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        crate::test_support::text_turn("catalog done"),
        crate::test_support::text_turn("fallback done"),
    ]));
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "named-wire-model"
        name = "Display Test Model"
        provider_wire = "openai"
        context_window = 8192
        max_output_tokens = 1024
    "#})
    .unwrap();
    let resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&wire),
        None,
        crate::subagent::ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: None,
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        },
        BTreeMap::new(),
        BTreeMap::new(),
        BTreeMap::new(),
        catalog,
    ));
    let spawner = AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_model_resolver(resolver);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let team = TeamHandle::new(spawner).with_event_sender(event_tx);

    let mut named_spec = SpawnSpec::new("use catalog model", dir.path());
    named_spec.model = Some("named-wire-model".to_owned());
    let named = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("named".to_owned()),
                ..TeamSpawnOptions::default()
            },
            named_spec,
        )
        .await
        .expect("spawn named");

    let fallback = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("fallback".to_owned()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("use default model", dir.path()),
        )
        .await
        .expect("spawn fallback");

    let named_snap =
        wait_for_snapshot(&team, &named, |s| s.state == TeammateState::Completed).await;
    let fallback_snap =
        wait_for_snapshot(&team, &fallback, |s| s.state == TeammateState::Completed).await;
    assert_eq!(named_snap.model, "Display Test Model");
    assert_eq!(fallback_snap.model, TEST_MODEL);

    let mut spawned_models = BTreeMap::new();
    while let Ok(event) = event_rx.try_recv() {
        if let TeamEvent::Spawned(snap) = event {
            spawned_models.insert(snap.name, snap.model);
        }
    }
    assert_eq!(
        spawned_models.get("named").map(String::as_str),
        Some("Display Test Model")
    );
    assert_eq!(
        spawned_models.get("fallback").map(String::as_str),
        Some(TEST_MODEL)
    );

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn foreground_subagent_promotes_to_background_and_lazily_persists_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory session store"),
    ));
    let gate = Arc::new(tokio::sync::Notify::new());
    let started = Arc::new(tokio::sync::Notify::new());

    let wire: Arc<dyn Wire> = Arc::new(PromoteGatedWire {
        started: Arc::clone(&started),
        gate: Arc::clone(&gate),
    });
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let team = TeamHandle::new(spawner).with_event_sender(event_tx);

    let (root_tx, _root_rx) = crate::agent::steering_channel();
    _ = team.mailbox().register(ROOT_PEER_ID.to_owned(), root_tx);

    let mut handle = team
        .spawn_foreground(
            TeamSpawnOptions {
                description: Some("investigate".to_owned()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("check status", dir.path()),
            None,
        )
        .await
        .expect("spawn foreground");

    started.notified().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let buffered = matches!(
                &lock_unpoisoned(&handle.bridge).mode,
                BridgeMode::Foreground {
                    buffered_events,
                    ..
                } if buffered_events
                    .iter()
                    .any(|ev| matches!(ev, AgentEvent::TextDelta(t) if t == "working..."))
            );
            if buffered {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("foreground runner should buffer pre-promotion TextDelta");

    assert_eq!(team.snapshots(), Vec::new());
    assert!(event_rx.try_recv().is_err());

    let promoted = handle
        .promote_to_background(Some(ROOT_PEER_ID.to_owned()))
        .await;
    let (name, session_id) = match promoted {
        PromoteOutcome::Promoted { name, session_id } => (name, session_id),
        PromoteOutcome::AlreadyFinished => panic!("expected promotion while gated"),
    };
    let session_id = session_id.expect("lazy child session should be created on promotion");
    assert_eq!(team.snapshots().len(), 1);
    assert_eq!(team.snapshots()[0].name, name);

    gate.notify_one();
    let done = wait_for_snapshot(&team, &name, |s| s.state == TeammateState::Completed).await;
    assert_eq!(done.session_id.as_deref(), Some(session_id.as_str()));

    let events: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
    let spawned_idx = events
        .iter()
        .position(|ev| matches!(ev, TeamEvent::Spawned(snap) if snap.name == name))
        .expect("expected TeamEvent::Spawned on promotion");
    let replayed_idx = events
        .iter()
        .position(|ev| matches!(ev, TeamEvent::AgentEvent { name: n, event: AgentEvent::TextDelta(t) } if n == &name && t == "working..."))
        .expect("expected buffered pre-promotion TextDelta to be replayed");
    let live_idx = events
        .iter()
        .position(|ev| matches!(ev, TeamEvent::AgentEvent { name: n, event: AgentEvent::TextDelta(t) } if n == &name && t == " done!"))
        .expect("expected post-promotion live TextDelta");
    assert!(
        spawned_idx < replayed_idx && replayed_idx < live_idx,
        "expected Spawned ({spawned_idx}) < replayed ({replayed_idx}) < live ({live_idx})"
    );

    let saved = store
        .lock()
        .unwrap()
        .load_active_messages(&session_id)
        .expect("load promoted child session messages");
    assert!(
        saved.len() >= 2,
        "expected prompt + assistant response persisted in child session, got {saved:?}"
    );

    let inbox = team.mailbox().drain_inbox(ROOT_PEER_ID);
    assert_eq!(inbox.len(), 1);
    assert!(inbox[0].body.contains("working... done!"));

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn foreground_subagent_promote_after_finish_is_race_free_and_leaves_no_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory session store"),
    ));
    let gate = Arc::new(tokio::sync::Notify::new());
    let started = Arc::new(tokio::sync::Notify::new());
    let wire: Arc<dyn Wire> = Arc::new(PromoteGatedWire {
        started: Arc::clone(&started),
        gate: Arc::clone(&gate),
    });
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let team = TeamHandle::new(spawner);

    let mut handle = team
        .spawn_foreground(
            TeamSpawnOptions::default(),
            SpawnSpec::new("quick task", dir.path()),
            None,
        )
        .await
        .expect("spawn foreground");

    started.notified().await;

    let cancel_probe = tokio::sync::Notify::new();
    cancel_probe.notify_one();
    tokio::select! {
        biased;
        _ = handle.wait() => panic!("handle should still be gated"),
        () = cancel_probe.notified() => {}
    }

    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if lock_unpoisoned(&handle.bridge).finished {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("foreground subagent should reach Finished state");

    assert_eq!(
        handle
            .promote_to_background(Some(ROOT_PEER_ID.to_owned()))
            .await,
        PromoteOutcome::AlreadyFinished
    );

    let result = handle.wait().await.expect("wait for real result");
    assert_eq!(result.text, "working... done!");
    assert_eq!(team.snapshots(), Vec::new());
    assert!(
        store
            .lock()
            .unwrap()
            .list_sessions(SessionArchiveFilter::All)
            .expect("list sessions")
            .is_empty(),
        "non-promoted foreground subagent must not create a session row"
    );

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn cancelled_background_subagent_flushes_partial_progress_to_session_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory session store"),
    ));
    let started = Arc::new(tokio::sync::Notify::new());

    let wire: Arc<dyn Wire> = Arc::new(StreamingThenHangingWire {
        started: Arc::clone(&started),
    });
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let team = TeamHandle::new(spawner).with_event_sender(event_tx);

    let mut spec = SpawnSpec::new("long research", dir.path());
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: None,
        title: Some("research".to_owned()),
    };
    let name = team
        .spawn_agent(TeamSpawnOptions::default(), spec)
        .await
        .expect("spawn persisted background subagent");

    started.notified().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = event_rx.recv().await {
            if matches!(
                event,
                TeamEvent::AgentEvent {
                    name: ref ev_name,
                    event: AgentEvent::TextDelta(ref text),
                } if ev_name == &name && text == "partial findings so far"
            ) {
                break;
            }
        }
    })
    .await
    .expect("background subagent should emit partial text before cancel");

    assert!(team.cancel_agent(&name));

    let cancelled = wait_for_snapshot(&team, &name, |s| s.state == TeammateState::Cancelled).await;
    let session_id = cancelled.session_id.expect("persisted session id");
    let saved = store
        .lock()
        .unwrap()
        .load_active_messages(&session_id)
        .expect("load cancelled child session messages");
    assert_eq!(
        saved.len(),
        2,
        "expected user prompt + flushed partial assistant text"
    );
    let text: String = saved[1]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("partial findings so far"),
        "expected partial progress flushed on cancel, got {:?}",
        saved[1]
    );

    _ = team.shutdown_all().await;
}

struct PromoteGatedWire {
    started: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Wire for PromoteGatedWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        let started = Arc::clone(&self.started);
        let gate = Arc::clone(&self.gate);
        let s = stream::unfold(0u8, move |step| {
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            async move {
                match step {
                    0 => {
                        started.notify_one();
                        Some((Ok(ResponseEvent::TextDelta("working...".into())), 1))
                    }
                    1 => {
                        gate.notified().await;
                        Some((Ok(ResponseEvent::TextDelta(" done!".into())), 2))
                    }
                    2 => Some((Ok(ResponseEvent::Done(StopReason::EndTurn)), 3)),
                    _ => None,
                }
            }
        });
        Ok(Box::pin(s))
    }
}

struct StreamingThenHangingWire {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Wire for StreamingThenHangingWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        let started = Arc::clone(&self.started);
        let s = stream::unfold(0u8, move |step| {
            let started = Arc::clone(&started);
            async move {
                if step == 0 {
                    started.notify_one();
                    Some((
                        Ok(ResponseEvent::TextDelta("partial findings so far".into())),
                        1,
                    ))
                } else {
                    std::future::pending::<()>().await;
                    None
                }
            }
        });
        Ok(Box::pin(s))
    }
}

#[test]
fn subagent_notification_summaries_extract_json_errors_and_fall_back_safely() {
    assert_eq!(
        super::summarize_subagent_error(
            r#"API error 429: {"error":{"message":"Rate limit exceeded"}}"#
        ),
        "API error 429: Rate limit exceeded"
    );
    assert_eq!(
        super::summarize_subagent_error(indoc! {r#"
            provider returned HTTP 400: {"error":{"message":"unknown model: raw-fast-wire-id","details":"extra"}}
            Note: `raw-fast-wire-id` is not a configured `[models.<key>]` alias, so it was sent as a raw wire model ID."#
        }),
        "provider returned HTTP 400: unknown model: raw-fast-wire-id"
    );
    assert_eq!(
        super::summarize_subagent_error(r#"{"message":"bad gateway"}"#),
        "bad gateway"
    );
    assert_eq!(
        super::summarize_subagent_error("line one\nline two"),
        "line one line two"
    );
    assert_eq!(super::summarize_subagent_error("   "), "subagent failed");

    assert_eq!(
        super::summarize_subagent_completion("\n\nFirst finding\nMore detail", "Audit"),
        "First finding"
    );
    assert_eq!(
        super::summarize_subagent_completion("   ", "Audit"),
        "Audit"
    );
    assert_eq!(
        super::summarize_subagent_completion("", ""),
        "completed with no text output"
    );
}

#[tokio::test]
async fn promoted_foreground_subagent_persists_wire_model_id_for_cataloged_model() {
    struct CatalogedResolver {
        wire: Arc<dyn Wire>,
        wire_model: String,
        display_name: String,
    }

    impl crate::subagent::ModelResolver for CatalogedResolver {
        fn resolve(
            &self,
            _profile: Option<&str>,
            _model: Option<&str>,
            _reasoning_effort: Option<crate::client::ReasoningEffort>,
        ) -> Result<crate::subagent::ResolvedModelTarget, SpawnError> {
            let mut target = test_target(
                &self.wire,
                &self.wire_model,
                "openai",
                ModelResolution::Inherited,
            );
            target.display_name = Some(self.display_name.clone());
            Ok(target)
        }
    }

    let dir = tempdir().unwrap();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let wire: Arc<dyn Wire> = Arc::new(PromoteGatedWire {
        started: Arc::clone(&started),
        gate: Arc::clone(&gate),
    });

    let spawner = AgentSpawner::new(Arc::clone(&wire), Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store))
        .with_model_resolver(Arc::new(CatalogedResolver {
            wire: Arc::clone(&wire),
            wire_model: TEST_MODEL_ALT.to_owned(),
            display_name: "Friendly Display Name".to_owned(),
        }));
    let team = TeamHandle::new(spawner);

    let mut handle = team
        .spawn_foreground(
            TeamSpawnOptions {
                name: Some("worker".into()),
                description: Some("Audit".into()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("Check catalog model", dir.path()),
            None,
        )
        .await
        .expect("spawn foreground");
    assert_eq!(handle.model(), "Friendly Display Name");

    started.notified().await;
    let PromoteOutcome::Promoted {
        session_id: Some(session_id),
        ..
    } = handle.promote_to_background(None).await
    else {
        panic!("expected promotion with created session_id");
    };
    gate.notify_one();

    let done = wait_for_snapshot(&team, "worker", |s| s.state == TeammateState::Completed).await;
    assert_eq!(done.model, "Friendly Display Name");

    let record = lock_unpoisoned(&store)
        .get_session(&session_id)
        .expect("read promoted child session")
        .expect("promoted child session must exist");
    assert_eq!(record.model, TEST_MODEL_ALT);

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn team_fork_with_persist_new_persists_across_oneshot_persistent_and_promoted_runs() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().unwrap()));
    lock_unpoisoned(&store)
        .create_session(
            "parent-session",
            "Parent",
            TEST_MODEL,
            &dir.path().to_string_lossy(),
        )
        .expect("create parent session");

    let fork_history = vec![
        Message::user("parent question"),
        Message::assistant("parent answer"),
    ];

    assert_forked_oneshot_persists(dir.path(), &store, fork_history.clone()).await;
    assert_forked_persistent_persists(dir.path(), &store, fork_history.clone()).await;
    assert_forked_persistent_compacted_followup_persists(dir.path(), &store, fork_history.clone())
        .await;
    assert_forked_promoted_persists(dir.path(), &store, fork_history).await;
}

async fn assert_forked_oneshot_persists(
    cwd: &std::path::Path,
    store: &Arc<Mutex<SessionStore>>,
    fork_history: Vec<Message>,
) {
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "oneshot reply",
        5,
        3,
    )]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(store));
    let team = TeamHandle::new(spawner);

    let mut spec = SpawnSpec::new("oneshot prompt", cwd);
    spec.context = SpawnContext::Fork(fork_history);
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: Some("parent-session".into()),
        title: Some("Forked oneshot".into()),
    };
    team.spawn_agent(
        TeamSpawnOptions {
            name: Some("oneshot".into()),
            ..TeamSpawnOptions::default()
        },
        spec,
    )
    .await
    .expect("spawn forked oneshot");

    let snap = wait_for_snapshot(&team, "oneshot", |s| s.state == TeammateState::Completed).await;
    let sid = snap.session_id.expect("oneshot session id");
    let msgs = lock_unpoisoned(store)
        .load_hydrated_active_messages(&sid)
        .expect("load oneshot messages");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0], Message::user("oneshot prompt"));
    assert_eq!(msgs[1], Message::assistant("oneshot reply"));
    _ = team.shutdown_all().await;
}

async fn assert_forked_persistent_persists(
    cwd: &std::path::Path,
    store: &Arc<Mutex<SessionStore>>,
    fork_history: Vec<Message>,
) {
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        text_turn_with_usage("turn 1 reply", 5, 3),
        text_turn_with_usage("turn 2 reply", 6, 4),
    ]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(store));
    let team = TeamHandle::new(spawner);

    let mut spec = SpawnSpec::new("persistent turn 1", cwd);
    spec.context = SpawnContext::Fork(fork_history);
    spec.lifecycle = SpawnLifecycle::Persistent;
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: Some("parent-session".into()),
        title: Some("Forked persistent".into()),
    };
    team.spawn_agent(
        TeamSpawnOptions {
            name: Some("worker".into()),
            ..TeamSpawnOptions::default()
        },
        spec,
    )
    .await
    .expect("spawn forked persistent");

    let turn1 = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 1
    })
    .await;
    let sid = turn1.session_id.expect("persistent session id");
    team.mailbox()
        .send("lead", "worker", "persistent turn 2")
        .expect("send turn 2 message");
    _ = wait_for_snapshot(&team, "worker", |s| {
        s.state == TeammateState::Waiting && s.turns == 2
    })
    .await;

    let msgs = lock_unpoisoned(store)
        .load_hydrated_active_messages(&sid)
        .expect("load persistent messages");
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[0], Message::user("persistent turn 1"));
    assert_eq!(msgs[1], Message::assistant("turn 1 reply"));
    assert_eq!(msgs[3], Message::assistant("turn 2 reply"));
    _ = team.shutdown_all().await;
}

async fn assert_forked_persistent_compacted_followup_persists(
    cwd: &std::path::Path,
    store: &Arc<Mutex<SessionStore>>,
    fork_history: Vec<Message>,
) {
    let plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            compaction: true,
            ..test_manifest("compactor")
        })
        .on_request("compaction/compact", |_| {
            ScriptedReply::Result(json!({ "summary": "## Goal\nCompacted fork summary" }))
        })
        .connect()
        .await
        .expect("connect compactor plugin"),
    );
    let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));

    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "call_read".into(),
                name: "read".into(),
                arguments: json!({}),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Usage(Usage {
                input_tokens: 9_000,
                output_tokens: 20,
                ..Usage::default()
            }),
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn_with_usage("compacted turn 1 reply", 100, 10),
        text_turn_with_usage("post-compaction turn 2 reply", 120, 12),
    ]));

    let mut parent_cfg = AgentConfig::new(TEST_MODEL);
    parent_cfg.context_window = Some(10_000);
    parent_cfg.compaction.enabled = true;
    parent_cfg.compaction.auto_compact_pct = 80;
    parent_cfg.compaction.reserve_tokens = 1_000;
    parent_cfg.compaction.keep_recent_tokens = 0;

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("read").read_only()));

    let parent = Agent::new(wire, Arc::new(tools), ToolContext::new(cwd), parent_cfg)
        .with_plugins(plugins)
        .with_session(Arc::clone(store), "parent-session");

    let team = TeamHandle::new(AgentSpawner::from_agent(&parent));
    let mut spec = SpawnSpec::new("compactable fork turn 1", cwd);
    spec.context = SpawnContext::Fork(fork_history);
    spec.lifecycle = SpawnLifecycle::Persistent;
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: Some("parent-session".into()),
        title: Some("Forked compacted".into()),
    };
    team.spawn_agent(
        TeamSpawnOptions {
            name: Some("compacted-worker".into()),
            ..TeamSpawnOptions::default()
        },
        spec,
    )
    .await
    .expect("spawn compacted forked persistent");

    let turn1 = wait_for_snapshot(&team, "compacted-worker", |s| {
        s.state == TeammateState::Waiting && s.turns >= 2
    })
    .await;
    let sid = turn1.session_id.expect("compacted session id");
    let turns_after_t1 = turn1.turns;

    team.mailbox()
        .send("lead", "compacted-worker", "post-compaction turn 2")
        .expect("send post-compaction follow-up");
    _ = wait_for_snapshot(&team, "compacted-worker", |s| {
        s.state == TeammateState::Waiting && s.turns > turns_after_t1
    })
    .await;

    let msgs = lock_unpoisoned(store)
        .load_hydrated_active_messages(&sid)
        .expect("load compacted persistent messages");
    assert!(
        msgs.iter().any(|m| {
            m.content.iter().any(|b| {
                matches!(b, ContentBlock::Text { text, .. } if text.contains("Compacted fork summary"))
            })
        }),
        "expected compaction summary in active history: {msgs:?}"
    );
    assert_eq!(
        msgs.last(),
        Some(&Message::assistant("post-compaction turn 2 reply"))
    );
    _ = team.shutdown_all().await;
}

async fn assert_forked_promoted_persists(
    cwd: &std::path::Path,
    store: &Arc<Mutex<SessionStore>>,
    fork_history: Vec<Message>,
) {
    let started = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let wire: Arc<dyn Wire> = Arc::new(PromoteGatedWire {
        started: Arc::clone(&started),
        gate: Arc::clone(&gate),
    });
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(store));
    let team = TeamHandle::new(spawner);

    let mut spec = SpawnSpec::new("promoted fork prompt", cwd);
    spec.context = SpawnContext::Fork(fork_history);
    let mut handle = team
        .spawn_foreground(
            TeamSpawnOptions {
                name: Some("promoted".into()),
                description: Some("Forked fg".into()),
                ..TeamSpawnOptions::default()
            },
            spec,
            None,
        )
        .await
        .expect("spawn forked foreground");
    started.notified().await;
    let PromoteOutcome::Promoted {
        session_id: Some(sid),
        ..
    } = handle.promote_to_background(None).await
    else {
        panic!("expected promoted session id");
    };
    gate.notify_one();
    _ = wait_for_snapshot(&team, "promoted", |s| s.state == TeammateState::Completed).await;

    let msgs = lock_unpoisoned(store)
        .load_hydrated_active_messages(&sid)
        .expect("load promoted messages");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0], Message::user("promoted fork prompt"));
    assert_eq!(msgs[1], Message::assistant("working... done!"));
    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn teammate_snapshot_populates_effort_context_window_and_accumulates_usage() {
    let dir = tempdir().expect("tempdir");
    let wire = Arc::new(ScriptedWire::new(vec![
        text_turn_with_usage("first turn", 150, 40),
        text_turn_with_usage("second turn", 90, 25),
    ]));
    let mut spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    spawner.default_reasoning_effort = Some(crate::client::ReasoningEffort::High);
    spawner.default_context_window = Some(128_000);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let team = TeamHandle::new(spawner).with_event_sender(tx);

    let name = "meta-worker";
    spawn_teammate(&team, name, SpawnSpec::new("check metadata", dir.path()))
        .await
        .expect("spawn meta-worker");

    let spawned_snapshot = loop {
        match rx.recv().await.expect("team event") {
            TeamEvent::Spawned(snap) if snap.name == name => break snap,
            _ => {}
        }
    };
    assert_eq!(
        spawned_snapshot.reasoning_effort,
        Some(crate::client::ReasoningEffort::High)
    );
    assert_eq!(spawned_snapshot.context_window, Some(128_000));
    assert_eq!(spawned_snapshot.usage, Usage::default());

    let after_turn_one = wait_for_snapshot(&team, name, |s| {
        s.state == TeammateState::Waiting && s.turns == 1
    })
    .await;
    assert_eq!(after_turn_one.usage.input_tokens, 150);
    assert_eq!(after_turn_one.usage.output_tokens, 40);

    team.mailbox()
        .send(ROOT_PEER_ID, name, "second turn prompt")
        .expect("send follow-up");

    let after_turn_two = wait_for_snapshot(&team, name, |s| {
        s.state == TeammateState::Waiting && s.turns == 2
    })
    .await;
    assert_eq!(after_turn_two.usage.input_tokens, 240);
    assert_eq!(after_turn_two.usage.output_tokens, 65);
    assert_eq!(
        after_turn_two.reasoning_effort,
        Some(crate::client::ReasoningEffort::High)
    );
    assert_eq!(after_turn_two.context_window, Some(128_000));
    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn promote_to_background_rolls_back_orphan_session_when_subagent_finishes_mid_promotion() {
    let dir = tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let wire: Arc<dyn Wire> = Arc::new(PromoteGatedWire {
        started: Arc::clone(&started),
        gate: Arc::clone(&gate),
    });
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let team = TeamHandle::new(spawner);

    let handle = team
        .spawn_foreground(
            TeamSpawnOptions {
                name: Some("racy-worker".into()),
                description: Some("Mid-promote finish".into()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("finish mid-promotion", dir.path()),
            None,
        )
        .await
        .expect("spawn foreground");
    let bridge = Arc::clone(&handle.bridge);
    started.notified().await;

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let held_store = Arc::clone(&store);
    let blocker = std::thread::spawn(move || {
        let _guard = lock_unpoisoned(&held_store);
        locked_tx.send(()).expect("signal store locked");
        release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("release store mutex before timeout");
    });
    locked_rx.recv().expect("store mutex locked");

    let mut handle = handle;
    let mut promote_fut = Box::pin(handle.promote_to_background(None));
    let mut noop_cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
        promote_fut.as_mut().poll(&mut noop_cx).is_pending(),
        "promote_to_background must pass prepare_promotion_session and park on the held store mutex"
    );

    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if lock_unpoisoned(&bridge).finished {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("foreground subagent finishes before promotion commits");

    release_tx.send(()).expect("release store mutex");
    blocker.join().expect("join blocker thread");

    // Confirm the background session creation task actually inserted the orphan child session
    // before promote_to_background resumes and rolls it back.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let count = lock_unpoisoned(&store)
                .list_sessions(SessionArchiveFilter::All)
                .expect("list sessions")
                .len();
            if count == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("orphan child session must be created before rollback deletes it");

    let outcome = promote_fut.await;
    assert_eq!(outcome, PromoteOutcome::AlreadyFinished);

    let result = handle.wait().await.expect("wait for completed result");
    assert_eq!(result.text, "working... done!");
    assert_eq!(team.snapshots(), Vec::new());
    assert!(
        lock_unpoisoned(&store)
            .list_sessions(SessionArchiveFilter::All)
            .expect("list sessions")
            .is_empty(),
        "orphan child session must be deleted when foreground subagent finishes mid-promotion"
    );

    _ = team.shutdown_all().await;
}

#[tokio::test]
async fn cancelling_prepare_spawn_rolls_back_slot_mailbox_and_session() {
    let dir = tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
        "reused slot ok",
        4,
        2,
    )]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let team = Arc::new(TeamHandle::new(spawner));

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let held_store = Arc::clone(&store);
    let blocker = std::thread::spawn(move || {
        let _guard = lock_unpoisoned(&held_store);
        locked_tx.send(()).expect("signal store locked");
        release_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("release store mutex before timeout");
    });
    locked_rx.recv().expect("store mutex locked");

    let team_for_spawn = Arc::clone(&team);
    let mut spec = SpawnSpec::new("cancelled spawn", dir.path());
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: None,
        title: Some("Cancelled".into()),
    };
    let spawn_task = tokio::spawn(async move {
        team_for_spawn
            .spawn_agent(
                TeamSpawnOptions {
                    name: Some("cancelled-worker".into()),
                    ..TeamSpawnOptions::default()
                },
                spec,
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if team
                .mailbox()
                .list_peers()
                .iter()
                .any(|p| p == "cancelled-worker")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("prepare_spawn should register mailbox and park on store mutex");

    // Uncommitted reservations must stay hidden from all team inspection and control surfaces.
    assert!(!team.has_active_oneshot());
    assert_eq!(team.snapshots(), Vec::new());
    assert!(team.snapshot("cancelled-worker").is_none());
    assert!(!team.cancel_agent("cancelled-worker"));

    spawn_task.abort();
    _ = spawn_task.await;

    assert!(
        !team
            .mailbox()
            .list_peers()
            .iter()
            .any(|p| p == "cancelled-worker"),
        "drop guard must unregister mailbox peer on cancellation"
    );
    assert!(!team.has_active_oneshot());

    release_tx.send(()).expect("release store mutex");
    blocker.join().expect("join blocker thread");

    // Flush the blocking pool so the cancelled task runs and observes cancellation.
    let remaining = with_session_store(&store, |guard| {
        guard.list_sessions(SessionArchiveFilter::All)
    })
    .await
    .expect("list sessions");
    assert!(
        remaining.is_empty(),
        "cancelled prepare_spawn must not leave an orphan session row: {remaining:?}"
    );

    // Slot was cleanly rolled back, so spawning the same name now succeeds.
    let reused = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("cancelled-worker".into()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("retry same name", dir.path()),
        )
        .await
        .expect("reusing rolled-back agent slot must succeed");
    assert_eq!(reused, "cancelled-worker");
    _ = wait_for_snapshot(&team, "cancelled-worker", |s| {
        s.state == TeammateState::Completed
    })
    .await;
    assert!(!team.has_active_oneshot());
    _ = team.shutdown_all().await;
}

struct PromoteGatedUsageWire {
    started: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Wire for PromoteGatedUsageWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        let started = Arc::clone(&self.started);
        let gate = Arc::clone(&self.gate);
        let s = stream::unfold(0u8, move |step| {
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            async move {
                match step {
                    0 => {
                        started.notify_one();
                        Some((Ok(ResponseEvent::TextDelta("working...".into())), 1))
                    }
                    1 => {
                        gate.notified().await;
                        Some((Ok(ResponseEvent::TextDelta(" done!".into())), 2))
                    }
                    2 => Some((
                        Ok(ResponseEvent::Usage(Usage {
                            input_tokens: 1_000,
                            output_tokens: 500,
                            ..Usage::default()
                        })),
                        3,
                    )),
                    3 => Some((Ok(ResponseEvent::Done(StopReason::EndTurn)), 4)),
                    _ => None,
                }
            }
        });
        Ok(Box::pin(s))
    }
}

#[tokio::test]
async fn promote_to_background_binds_child_session_for_cost_roll_up() {
    struct PricedResolver {
        wire: Arc<dyn Wire>,
        pricing: crate::catalog::ModelPricing,
    }

    impl crate::subagent::ModelResolver for PricedResolver {
        fn resolve(
            &self,
            _profile: Option<&str>,
            _model: Option<&str>,
            _reasoning_effort: Option<crate::client::ReasoningEffort>,
        ) -> Result<crate::subagent::ResolvedModelTarget, SpawnError> {
            let mut target =
                test_target(&self.wire, TEST_MODEL, "openai", ModelResolution::Inherited);
            target.pricing = Some(self.pricing);
            Ok(target)
        }
    }

    let dir = tempdir().expect("tempdir");
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open store"),
    ));
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let wire: Arc<dyn Wire> = Arc::new(PromoteGatedUsageWire {
        started: Arc::clone(&started),
        gate: Arc::clone(&gate),
    });

    let pricing = crate::catalog::ModelPricing {
        input: 10.0,
        output: 20.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };
    let wire_for_resolver = Arc::clone(&wire);
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store))
        .with_model_resolver(Arc::new(PricedResolver {
            wire: wire_for_resolver,
            pricing,
        }));
    let team = TeamHandle::new(spawner);

    let mut handle = team
        .spawn_foreground(
            TeamSpawnOptions {
                name: Some("costed-worker".into()),
                description: Some("Promote cost check".into()),
                ..TeamSpawnOptions::default()
            },
            SpawnSpec::new("work and report cost", dir.path()),
            None,
        )
        .await
        .expect("spawn foreground");
    started.notified().await;

    let child_session_id = match handle.promote_to_background(None).await {
        PromoteOutcome::Promoted {
            session_id: Some(sid),
            ..
        } => sid,
        other => panic!("expected promotion with child session id, got {other:?}"),
    };

    gate.notify_one();
    _ = wait_for_snapshot(&team, "costed-worker", |s| {
        s.state == TeammateState::Completed
    })
    .await;

    let session = lock_unpoisoned(&store)
        .get_session(&child_session_id)
        .expect("get child session")
        .expect("child session exists");
    assert_eq!(
        session.cost_micros,
        Some(20_000),
        "promoted foreground subagent must bind child session so turn costs roll up"
    );

    _ = team.shutdown_all().await;
}
