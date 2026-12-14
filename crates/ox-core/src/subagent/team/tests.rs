use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;
use serde_json::json;
use tempfile::tempdir;

use super::*;
use crate::client::{ClientError, EventStream, Request, Wire};
use crate::message::ContentBlock;
use crate::session::SessionStore;
use crate::test_support::{
    ScriptedTurn, ScriptedWire, TEST_MODEL, error_turn, text_turn_with_usage, tool_call_turn,
};
use crate::tools::ToolRegistry;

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
        crate::lock_unpoisoned(&self.requests).clone()
    }
}

#[async_trait]
impl Wire for GatedWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let turn_index = {
            let mut requests = crate::lock_unpoisoned(&self.requests);
            requests.push(req);
            requests.len()
        };

        if turn_index == 1 {
            self.first_turn_entered.notify_one();
            self.release_first_turn.notified().await;
        }

        let turn = crate::lock_unpoisoned(&self.turns)
            .pop_front()
            .expect("GatedWire ran out of turns");
        turn.map(|events| Box::pin(stream::iter(events)) as EventStream)
    }
}

/// Deterministic multi-peer wire that routes scripted turns by [`Request::system`] peer key.
struct RoutingWire {
    queues: Mutex<BTreeMap<String, VecDeque<ScriptedTurn>>>,
    recorded: Mutex<BTreeMap<String, Vec<Request>>>,
}

impl RoutingWire {
    fn new(queues: BTreeMap<String, Vec<ScriptedTurn>>) -> Self {
        let queues = queues
            .into_iter()
            .map(|(k, v)| (k, VecDeque::from(v)))
            .collect();
        Self {
            queues: Mutex::new(queues),
            recorded: Mutex::new(BTreeMap::new()),
        }
    }

    fn recorded_for(&self, key: &str) -> Vec<Request> {
        crate::lock_unpoisoned(&self.recorded)
            .get(key)
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl Wire for RoutingWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let key = req
            .system
            .clone()
            .expect("RoutingWire expects system prompt to identify peer");
        crate::lock_unpoisoned(&self.recorded)
            .entry(key.clone())
            .or_default()
            .push(req);

        let turn = crate::lock_unpoisoned(&self.queues)
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("no scripted turn remaining for peer `{key}`"));
        turn.map(|events| Box::pin(stream::iter(events)) as EventStream)
    }
}

async fn wait_for_snapshot(
    team: &TeamHandle,
    name: &str,
    predicate: impl Fn(&TeammateSnapshot) -> bool,
) -> TeammateSnapshot {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(snapshot) = team.snapshots().into_iter().find(|s| s.name == name)
                && predicate(&snapshot)
            {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for teammate `{name}` snapshot condition"))
}

fn message_text(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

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

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(spawner);

    let mut bob_spec = SpawnSpec::new("wait for tasks", dir.path());
    bob_spec.system_prompt = Some("bob".to_owned());
    team.spawn_teammate("bob", bob_spec).unwrap();

    let bob_idle = wait_for_snapshot(&team, "bob", |s| {
        s.state == TeammateState::Waiting && s.turns == 1
    })
    .await;
    assert_eq!(bob_idle.turns, 1);

    let mut alice_spec = SpawnSpec::new("coordinate with bob", dir.path());
    alice_spec.system_prompt = Some("alice".to_owned());
    team.spawn_teammate("alice", alice_spec).unwrap();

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
    let final_snapshots = team.shutdown().await;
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

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(spawner);

    let mut spec = SpawnSpec::new("start worker", dir.path());
    spec.allowed_tools = Some(Vec::new());
    team.spawn_teammate("worker", spec).unwrap();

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

    let final_snapshots = team.shutdown().await;
    assert_eq!(final_snapshots.len(), 1);
    assert_eq!(final_snapshots[0].state, TeammateState::Completed);
    assert_eq!(final_snapshots[0].turns, 2);
}

#[tokio::test]
async fn spawn_teammate_rejects_invalid_and_duplicate_names() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage("ok", 2, 1)]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(spawner);

    assert_eq!(
        team.spawn_teammate("   ", SpawnSpec::new("hi", dir.path())),
        Err(SpawnError::InvalidTeammateName("   ".to_owned()))
    );
    assert_eq!(
        team.spawn_teammate("*", SpawnSpec::new("hi", dir.path())),
        Err(SpawnError::InvalidTeammateName("*".to_owned()))
    );

    team.spawn_teammate("alice", SpawnSpec::new("hi", dir.path()))
        .unwrap();
    assert_eq!(
        team.spawn_teammate("alice", SpawnSpec::new("hi again", dir.path())),
        Err(SpawnError::DuplicateTeammate("alice".to_owned()))
    );

    let final_snapshots = team.shutdown().await;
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

    team.spawn_teammate("worker", SpawnSpec::new("run", dir.path()))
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

    let final_snapshots = team.shutdown().await;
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

    let spawner = AgentSpawner::new(wire.clone(), Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(spawner);

    team.spawn_teammate("worker", SpawnSpec::new("start task", dir.path()))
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

    let final_snapshots = team.shutdown().await;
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
    team.spawn_teammate("worker", spec).unwrap();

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

    let final_snapshots = team.shutdown().await;
    assert_eq!(final_snapshots.len(), 1);
    assert_eq!(final_snapshots[0].state, TeammateState::Completed);
    assert_eq!(
        final_snapshots[0].session_id.as_deref(),
        Some(session_id.as_str())
    );

    let store = crate::lock_unpoisoned(&store);
    let sessions = store.list_sessions().unwrap();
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

#[test]
fn spawn_teammate_rejects_reserved_session_prefix() {
    let dir = tempdir().unwrap();
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL);
    let team = TeamHandle::new(spawner);

    let err = team
        .spawn_teammate("session:abc123", SpawnSpec::new("hi", dir.path()))
        .expect_err("session: prefix must be rejected");
    assert!(matches!(err, SpawnError::InvalidTeammateName(name) if name == "session:abc123"));
}
