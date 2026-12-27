use std::path::Path;
use std::sync::{Arc, RwLock};

use ox_core::agent::steering_channel;
use ox_core::hooks::{HookRunner, PermissionDecision};
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::message::BackgroundNotification;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    AuthChallengeParams, HOST_METHOD_LIST_PEERS, HOST_METHOD_NOTICE, HOST_METHOD_SEND_MESSAGE,
    HOST_METHOD_STANDING_STATE, HostCallback as _, HostNoticeParams, HostStandingStateParams,
    METHOD_AUTH_CHALLENGE, METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED,
    PluginNoticeSeverity, PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskOutputParams,
    TaskOutputStream, TaskStartedParams,
};
use ox_core::subagent::AgentSpawner;
use ox_core::test_support::{ScriptedWire, TEST_MODEL};
use ox_core::tools::ToolRegistry;
use serde_json::json;
use tempfile::TempDir;

use super::super::{ScopedHostCallback, SessionContextUpdate, WorkspaceHostCallback};
use super::test_callback;

#[tokio::test]
async fn workspace_host_callback_tracks_plugin_tasks_and_delivers_completions() {
    let dir = TempDir::new().expect("create temp dir");
    let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
    let (callback, mailbox) = test_task_callback(dir.path(), task_tx);

    let scoped = ScopedHostCallback::new("configured-tools".into(), Arc::clone(&callback));
    scoped.set_manifest_name("tools".into());

    let started = TaskStartedParams {
        task_id: "bg-1".into(),
        kind: "bash".into(),
        label: "cargo test".into(),
        description: Some("Run tests".into()),
        output_path: Some("/tmp/bg-1.log".into()),
        agent_id: Some("teammate:worker-1".into()),
        session_id: None,
    };
    let output = TaskOutputParams {
        task_id: "bg-1".into(),
        stream: TaskOutputStream::Stdout,
        chunk: "test ok\n".into(),
        session_id: None,
    };
    let finished = TaskFinishedParams {
        task_id: "bg-1".into(),
        state: TaskFinalState::Completed,
        exit_code: Some(0),
        summary: Some("all passed".into()),
        session_id: None,
    };

    scoped
        .handle_notification(METHOD_TASK_STARTED, serde_json::to_value(&started).unwrap())
        .await;
    scoped
        .handle_notification(METHOD_TASK_OUTPUT, serde_json::to_value(&output).unwrap())
        .await;
    scoped
        .handle_notification(
            METHOD_TASK_FINISHED,
            serde_json::to_value(&finished).unwrap(),
        )
        .await;

    assert_eq!(
        task_rx.try_recv().expect("started event"),
        PluginTaskEvent::Started {
            plugin_name: "tools".into(),
            params: started,
        }
    );
    assert_eq!(
        task_rx.try_recv().expect("output event"),
        PluginTaskEvent::Output {
            plugin_name: "tools".into(),
            params: output,
        }
    );
    assert_eq!(
        task_rx.try_recv().expect("finished event"),
        PluginTaskEvent::Finished {
            plugin_name: "tools".into(),
            params: finished,
        }
    );

    let worker_inbox = mailbox.drain_inbox("worker-1");
    assert_eq!(worker_inbox.len(), 1);
    assert_eq!(worker_inbox[0].from, "plugin:tools");
    assert!(worker_inbox[0].body.contains("bg-1"));
    assert!(worker_inbox[0].body.contains("cargo test"));
    assert!(worker_inbox[0].body.contains("completed (exit code 0)"));
    assert!(worker_inbox[0].body.contains("Summary: all passed"));
    assert!(worker_inbox[0].body.contains("Output log: /tmp/bg-1.log"));
    match &worker_inbox[0].notification {
        Some(BackgroundNotification::Task(task_note)) => {
            assert_eq!(task_note.task_id, "bg-1");
            assert_eq!(task_note.kind, "bash");
            assert_eq!(task_note.label, "cargo test");
            assert_eq!(task_note.status, TaskFinalState::Completed);
            assert_eq!(task_note.exit_code, Some(0));
            assert!(task_note.duration_ms.is_some());
            assert_eq!(task_note.detail, "all passed");
            assert_eq!(task_note.output_path.as_deref(), Some("/tmp/bg-1.log"));
        }
        other => panic!("expected structured Task notification, got {other:?}"),
    }
    assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);

    scoped
        .handle_notification(
            METHOD_TASK_STARTED,
            json!({ "task_id": "bg-2", "kind": "bash", "label": "npm run dev" }),
        )
        .await;
    scoped
        .handle_notification(
            METHOD_TASK_FINISHED,
            json!({ "task_id": "bg-2", "state": "cancelled" }),
        )
        .await;

    let root_inbox = mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(root_inbox.len(), 1);
    assert!(root_inbox[0].body.contains("bg-2"));
    assert!(root_inbox[0].body.contains("cancelled"));
}

#[tokio::test]
async fn workspace_host_callback_falls_back_to_root_when_originating_agent_unregisters() {
    let dir = TempDir::new().expect("create temp dir");
    let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
    let (callback, mailbox) = test_task_callback(dir.path(), task_tx);

    let scoped = ScopedHostCallback::new("tools".into(), Arc::clone(&callback));
    scoped
        .handle_notification(
            METHOD_TASK_STARTED,
            json!({
                "task_id": "bg-orphan",
                "kind": "bash",
                "label": "long build",
                "agent_id": "subagent:worker-1",
            }),
        )
        .await;
    _ = task_rx.try_recv().expect("started event");

    mailbox.unregister("worker-1");

    scoped
        .handle_notification(
            METHOD_TASK_FINISHED,
            json!({
                "task_id": "bg-orphan",
                "state": "completed",
                "exit_code": 0,
            }),
        )
        .await;

    let root_inbox = mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(root_inbox.len(), 1);
    assert_eq!(root_inbox[0].from, "plugin:tools");
    assert!(matches!(
        &root_inbox[0].notification,
        Some(BackgroundNotification::Task(task)) if task.task_id == "bg-orphan"
    ));
    assert!(root_inbox[0].body.contains("completed (exit code 0)"));
}

#[tokio::test]
async fn workspace_host_callback_fails_orphaned_tasks_on_disconnect_and_reload() {
    let dir = TempDir::new().expect("create temp dir");
    let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
    let (callback, mailbox) = test_task_callback(dir.path(), task_tx);

    let tools_scoped = ScopedHostCallback::new("tools".into(), Arc::clone(&callback));
    let builder_scoped = ScopedHostCallback::new("builder".into(), Arc::clone(&callback));

    tools_scoped
        .handle_notification(
            METHOD_TASK_STARTED,
            json!({
                "task_id": "t-1",
                "kind": "bash",
                "label": "dev server",
                "agent_id": "worker-1",
            }),
        )
        .await;
    builder_scoped
        .handle_notification(
            METHOD_TASK_STARTED,
            json!({
                "task_id": "t-2",
                "kind": "build",
                "label": "cargo watch",
                "agent_id": "subagent:worker-1",
            }),
        )
        .await;
    _ = task_rx.try_recv().expect("t-1 started");
    _ = task_rx.try_recv().expect("t-2 started");

    tools_scoped.handle_disconnect().await;

    let disconnect_event = task_rx.try_recv().expect("t-1 failed on disconnect");
    assert_eq!(disconnect_event.plugin_name(), "tools");
    assert_eq!(disconnect_event.task_id(), "t-1");
    assert!(matches!(
        disconnect_event,
        PluginTaskEvent::Finished {
            params: TaskFinishedParams {
                state: TaskFinalState::Failed,
                exit_code: None,
                summary: Some(ref msg),
                ..
            },
            ..
        } if msg == "plugin process disconnected"
    ));
    assert!(task_rx.try_recv().is_err());

    let worker_inbox = mailbox.drain_inbox("worker-1");
    assert_eq!(worker_inbox.len(), 1);
    assert!(worker_inbox[0].body.contains("t-1"));
    assert!(worker_inbox[0].body.contains("plugin process disconnected"));
    assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);

    callback.fail_all_tasks("plugin reloaded");

    let reload_event = task_rx.try_recv().expect("t-2 failed on reload");
    assert_eq!(reload_event.plugin_name(), "builder");
    assert_eq!(reload_event.task_id(), "t-2");
    assert!(matches!(
        reload_event,
        PluginTaskEvent::Finished {
            params: TaskFinishedParams {
                state: TaskFinalState::Failed,
                exit_code: None,
                summary: Some(ref msg),
                ..
            },
            ..
        } if msg == "plugin reloaded"
    ));

    let worker_inbox = mailbox.drain_inbox("worker-1");
    assert_eq!(worker_inbox.len(), 1);
    assert!(worker_inbox[0].body.contains("t-2"));
    assert!(worker_inbox[0].body.contains("plugin reloaded"));

    builder_scoped.handle_disconnect().await;
    assert!(task_rx.try_recv().is_err());
    assert_eq!(mailbox.drain_inbox(ROOT_PEER_ID), []);
}

#[tokio::test]
async fn reload_disconnect_does_not_clobber_replacement_instance_state() {
    async fn seed_instance(
        scoped: &ScopedHostCallback,
        standing: usize,
        notice_msg: &str,
        task_id: &str,
    ) {
        scoped
            .handle_notification(
                HOST_METHOD_STANDING_STATE,
                serde_json::to_value(HostStandingStateParams {
                    active_count: standing,
                })
                .expect("serialize"),
            )
            .await;
        scoped
            .handle_notification(
                HOST_METHOD_NOTICE,
                serde_json::to_value(HostNoticeParams {
                    key: "loop".into(),
                    message: Some(notice_msg.into()),
                    started_at_ms: None,
                    severity: PluginNoticeSeverity::Info,
                    session_id: None,
                })
                .expect("serialize"),
            )
            .await;
        scoped
            .handle_notification(
                METHOD_TASK_STARTED,
                serde_json::to_value(TaskStartedParams {
                    task_id: task_id.into(),
                    kind: "job".into(),
                    label: task_id.into(),
                    description: None,
                    output_path: None,
                    agent_id: None,
                    session_id: None,
                })
                .expect("serialize"),
            )
            .await;
    }

    let dir = TempDir::new().expect("create temp dir");
    let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
    let (notice_tx, mut notice_rx) = tokio::sync::mpsc::unbounded_channel();
    let (callback, mailbox) = test_task_callback(dir.path(), task_tx);
    callback.set_notice_sender(Some(notice_tx));

    let old_scoped = ScopedHostCallback::new("goal".into(), Arc::clone(&callback));
    old_scoped.set_manifest_name("goal".into());
    seed_instance(&old_scoped, 2, "Old loop", "old-task").await;

    let new_scoped = ScopedHostCallback::new("goal".into(), Arc::clone(&callback));
    new_scoped.set_manifest_name("goal".into());
    seed_instance(&new_scoped, 1, "New loop", "new-task").await;

    while notice_rx.try_recv().is_ok() {}
    while task_rx.try_recv().is_ok() {}
    _ = mailbox.drain_inbox(ROOT_PEER_ID);

    // An explicit clear notice from the old instance is suppressed while the replacement holds it.
    old_scoped
        .handle_notification(
            HOST_METHOD_NOTICE,
            serde_json::to_value(HostNoticeParams {
                key: "loop".into(),
                message: None,
                started_at_ms: None,
                severity: PluginNoticeSeverity::Info,
                session_id: None,
            })
            .expect("serialize"),
        )
        .await;
    assert!(notice_rx.try_recv().is_err());

    old_scoped.handle_disconnect().await;

    assert_eq!(callback.active_standing_hooks(), 1);
    assert!(notice_rx.try_recv().is_err());
    let failed_event = task_rx.try_recv().expect("old task failure event");
    assert!(matches!(
        failed_event,
        PluginTaskEvent::Finished {
            ref params,
            ..
        } if params.task_id == "old-task" && params.state == TaskFinalState::Failed
    ));
    assert!(task_rx.try_recv().is_err());
    let root_inbox = mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(root_inbox.len(), 1);
    assert!(root_inbox[0].body.contains("old-task"));
}

#[tokio::test]
async fn per_session_mailbox_isolates_send_message_list_peers_and_task_completions() {
    let dir = TempDir::new().expect("tempdir");
    let (task_tx, mut task_rx) = tokio::sync::mpsc::unbounded_channel();
    let (callback, default_mailbox) = test_task_callback(dir.path(), task_tx);
    let session_mailbox = register_mailbox_session(&callback, "session-a", dir.path());

    let listed = callback
        .handle_request(HOST_METHOD_LIST_PEERS, json!({ "session_id": "session-a" }))
        .await
        .expect("list_peers for session-a");
    let peers: Vec<String> = serde_json::from_value(listed["peers"].clone()).expect("peers");
    assert!(peers.contains(&"session-peer".to_owned()));
    assert!(!peers.contains(&"worker-1".to_owned()));

    _ = callback
        .handle_request(
            HOST_METHOD_SEND_MESSAGE,
            json!({
                "to": "session-peer",
                "body": "hello session-a",
                "session_id": "session-a"
            }),
        )
        .await
        .expect("send_message to session-peer");
    let peer_inbox = session_mailbox.drain_inbox("session-peer");
    assert_eq!(peer_inbox.len(), 1);
    assert_eq!(peer_inbox[0].body, "hello session-a");
    assert_eq!(default_mailbox.drain_inbox("worker-1"), []);

    let scoped = ScopedHostCallback::new("tools".into(), Arc::clone(&callback));
    scoped
        .handle_notification(
            METHOD_TASK_STARTED,
            serde_json::to_value(TaskStartedParams {
                task_id: "bg-session".into(),
                kind: "bash".into(),
                label: "echo hi".into(),
                description: None,
                output_path: None,
                agent_id: None,
                session_id: Some("session-a".into()),
            })
            .expect("serialize started"),
        )
        .await;
    scoped
        .handle_notification(
            METHOD_TASK_FINISHED,
            serde_json::to_value(TaskFinishedParams {
                task_id: "bg-session".into(),
                state: TaskFinalState::Completed,
                exit_code: Some(0),
                summary: None,
                session_id: None,
            })
            .expect("serialize finished"),
        )
        .await;

    let root_inbox = session_mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(root_inbox.len(), 1);
    assert!(root_inbox[0].body.contains("bg-session"));
    assert_eq!(default_mailbox.drain_inbox(ROOT_PEER_ID), []);

    scoped
        .handle_notification(
            METHOD_TASK_STARTED,
            serde_json::to_value(TaskStartedParams {
                task_id: "bg-orphan".into(),
                kind: "bash".into(),
                label: "sleep 60".into(),
                description: None,
                output_path: None,
                agent_id: None,
                session_id: Some("session-a".into()),
            })
            .expect("serialize orphan started"),
        )
        .await;
    callback.fail_plugin_tasks("tools", "plugin crashed");

    let orphan_inbox = session_mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(orphan_inbox.len(), 1);
    assert!(orphan_inbox[0].body.contains("bg-orphan"));
    assert!(orphan_inbox[0].body.contains("plugin crashed"));
    assert_eq!(default_mailbox.drain_inbox(ROOT_PEER_ID), []);

    _ = task_rx.try_recv().expect("bg-session started");
    _ = task_rx.try_recv().expect("bg-session finished");
    _ = task_rx.try_recv().expect("bg-orphan started");
    let orphan_event = task_rx.try_recv().expect("bg-orphan finished");
    assert!(matches!(
        orphan_event,
        PluginTaskEvent::Finished {
            params: TaskFinishedParams {
                task_id,
                session_id: Some(session_id),
                ..
            },
            ..
        } if task_id == "bg-orphan" && session_id == "session-a"
    ));
}

#[tokio::test]
async fn handle_task_finished_falls_back_to_params_session_id_for_untracked_task() {
    let dir = TempDir::new().expect("tempdir");
    let (task_tx, _task_rx) = tokio::sync::mpsc::unbounded_channel();
    let (callback, default_mailbox) = test_task_callback(dir.path(), task_tx);
    let session_mailbox = register_mailbox_session(&callback, "session-a", dir.path());

    let scoped = ScopedHostCallback::new("tools".into(), Arc::clone(&callback));
    scoped
        .handle_notification(
            METHOD_TASK_FINISHED,
            serde_json::to_value(TaskFinishedParams {
                task_id: "bg-untracked".into(),
                state: TaskFinalState::Completed,
                exit_code: Some(0),
                summary: None,
                session_id: Some("session-a".into()),
            })
            .expect("serialize untracked finished"),
        )
        .await;

    let untracked_inbox = session_mailbox.drain_inbox(ROOT_PEER_ID);
    assert_eq!(untracked_inbox.len(), 1);
    assert!(untracked_inbox[0].body.contains("bg-untracked"));
    assert_eq!(default_mailbox.drain_inbox(ROOT_PEER_ID), []);
}

fn register_mailbox_session(
    callback: &WorkspaceHostCallback,
    session_id: &str,
    workdir: &Path,
) -> Arc<AgentMailbox> {
    let session_mailbox = Arc::new(AgentMailbox::new());
    let (s_root_tx, _s_root_rx) = steering_channel();
    let (s_peer_tx, _s_peer_rx) = steering_channel();
    _ = session_mailbox.register(ROOT_PEER_ID, s_root_tx);
    _ = session_mailbox.register("session-peer", s_peer_tx);

    let wire: Arc<dyn ox_core::client::Wire> = Arc::new(ScriptedWire::from_turns([]));
    let tools = Arc::new(ToolRegistry::new());
    callback.register_session(
        session_id.to_owned(),
        SessionContextUpdate {
            workdir: workdir.to_path_buf(),
            trusted: Some(true),
            hooks: HookRunner::default(),
            tools: Arc::clone(&tools),
            base_spawner: AgentSpawner::new(Arc::clone(&wire), tools, TEST_MODEL.to_owned()),
            team: None,
            mailbox: Some(Arc::clone(&session_mailbox)),
            subagent_permission_handler: None,
            session_mode: Arc::new(RwLock::new(SessionMode::Manual)),
            wire,
            model: TEST_MODEL.to_owned(),
            model_resolver: None,
        },
        Arc::new(AllowAllHandler),
    );
    session_mailbox
}

struct AllowAllHandler;

#[async_trait::async_trait]
impl ox_core::agent::PermissionHandler for AllowAllHandler {
    async fn check(
        &self,
        _req: &ox_core::permissions::PermissionRequest<'_>,
    ) -> PermissionDecision {
        PermissionDecision::Allow
    }
}

fn test_task_callback(
    workdir: &Path,
    task_tx: tokio::sync::mpsc::UnboundedSender<PluginTaskEvent>,
) -> (Arc<WorkspaceHostCallback>, Arc<AgentMailbox>) {
    let callback = Arc::new(test_callback(workdir).with_task_event_sender(Some(task_tx)));
    let mailbox = Arc::new(AgentMailbox::new());
    let (root_tx, _root_rx) = steering_channel();
    let (worker_tx, _worker_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, root_tx);
    _ = mailbox.register("worker-1", worker_tx);
    callback.set_mailbox(Some(Arc::clone(&mailbox)));
    (callback, mailbox)
}

#[tokio::test]
async fn workspace_host_callback_forwards_auth_challenge_notifications_to_notice_channel() {
    let dir = TempDir::new().expect("create temp dir");
    let callback = Arc::new(test_callback(dir.path()));
    let (notice_tx, mut notice_rx) = tokio::sync::mpsc::unbounded_channel();
    callback.set_notice_sender(Some(notice_tx));

    let scoped = ScopedHostCallback::new("auth-openai".into(), Arc::clone(&callback));
    scoped.set_manifest_name("auth-openai".into());

    let challenge = AuthChallengeParams {
        message: "Sign in to continue".to_owned(),
        verification_url: Some("https://auth.example.test/device".to_owned()),
        user_code: Some("ABCD-1234".to_owned()),
        expires_in_secs: Some(300),
    };
    scoped
        .handle_notification(
            METHOD_AUTH_CHALLENGE,
            serde_json::to_value(&challenge).expect("serialize challenge"),
        )
        .await;

    let event = notice_rx.try_recv().expect("forwarded auth challenge");
    assert_eq!(event.plugin_name, "auth-openai");
    assert_eq!(event.params.key, "auth.challenge");
    assert_eq!(event.params.severity, PluginNoticeSeverity::Accent);
    assert_eq!(
        event.params.message.as_deref(),
        Some("Sign in to continue | URL: https://auth.example.test/device | Code: ABCD-1234")
    );

    // When message already contains URL and code, do not repeat them.
    let inline_challenge = AuthChallengeParams {
        message: "Open https://auth.example.test/device and enter code CODE-9876".to_owned(),
        verification_url: Some("https://auth.example.test/device".to_owned()),
        user_code: Some("CODE-9876".to_owned()),
        expires_in_secs: None,
    };
    scoped
        .handle_notification(
            METHOD_AUTH_CHALLENGE,
            serde_json::to_value(&inline_challenge).expect("serialize inline challenge"),
        )
        .await;
    let inline_event = notice_rx.try_recv().expect("forwarded inline challenge");
    assert_eq!(
        inline_event.params.message.as_deref(),
        Some("Open https://auth.example.test/device and enter code CODE-9876")
    );
}
