use std::sync::Arc;

use ox_core::agent::{
    Agent, AgentEvent, CancellationToken, DetachHandle, SteeringMessage, SteeringMode,
    SteeringOrigin, SteeringReceiver, SteeringSender, steering_channel,
};
use ox_core::mailbox::{PeerMessage, ROOT_PEER_ID};
use ox_core::message::{ContentBlock, Message};
use ox_core::session::{
    DEFAULT_SESSION_TITLE, ForkPoint, SessionError, derive_session_title_from_message,
    is_placeholder_session_title, is_user_turn, with_session_store,
};
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::compact::cancel_active_recap;
use super::session::update_peer_session_handle;
use crate::app::{App, SideChatState, TaskId};
use crate::input::overlay::Overlay;
use crate::notices::NoticeSeverity;
use crate::runner::{
    ActiveBtw, ActiveSideTurn, ActiveTurn, BackgroundEvent, LoopContext, RunnerHost,
};

pub(super) async fn handle_submit_action<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
    content: Vec<ContentBlock>,
    loaded_skills: Vec<String>,
    display_content: Option<Vec<ContentBlock>>,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);
    if ctx.app.is_loading_plugins() {
        ctx.app
            .queue_pending_submit(content, loaded_skills, display_content);
    } else {
        let messages =
            ctx.app
                .submit_user_blocks_with_display(content, loaded_skills, display_content);
        start_agent_turn(ctx.app, messages, &mut ctx.state.active_turn, ctx.host).await;
    }
}

pub(super) async fn start_agent_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    messages: Vec<Message>,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) {
    let (tx, rx) = steering_channel();
    if let Some(mailbox) = app.mailbox() {
        mailbox.rebind_and_replay(ROOT_PEER_ID, tx.clone());
    }
    start_agent_turn_with_channel(
        app,
        messages,
        tx,
        rx,
        active_turn,
        host,
        SteeringOrigin::User,
    )
    .await;
}

pub(in crate::runner) async fn start_mailbox_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    pending: &[PeerMessage],
    active_turn: &mut ActiveTurn,
    host: &mut H,
) {
    let (tx, rx) = steering_channel();
    if let Some(mailbox) = app.mailbox() {
        mailbox.rebind_and_replay(ROOT_PEER_ID, tx.clone());
    }
    let messages = app.submit_prebuilt_user_message(PeerMessage::to_user_message(pending));
    start_agent_turn_with_channel(
        app,
        messages,
        tx,
        rx,
        active_turn,
        host,
        SteeringOrigin::PeerMail,
    )
    .await;
}

async fn start_agent_turn_with_channel<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    messages: Vec<Message>,
    tx: SteeringSender,
    rx: SteeringReceiver,
    active_turn: &mut ActiveTurn,
    host: &mut H,
    origin: SteeringOrigin,
) {
    let derived_title = (origin == SteeringOrigin::User)
        .then(|| {
            messages
                .last()
                .filter(|message| is_user_turn(message))
                .and_then(derive_session_title_from_message)
        })
        .flatten();

    if app.root_session_id().is_none() && app.session_store().is_some() {
        let initial_title = derived_title.as_deref().unwrap_or(DEFAULT_SESSION_TITLE);
        match host
            .ensure_session(
                initial_title,
                app.root_model(),
                app.root_cwd().unwrap_or("."),
            )
            .await
        {
            Ok(Some(new_id)) => {
                app.set_session_id(new_id.clone());
                update_peer_session_handle(app, &new_id, Some(initial_title.to_owned()));
            }
            Ok(None) => {}
            Err(err) => {
                app.push_root_system_message(format!("failed to create session: {err}"));
            }
        }
    } else if let (Some(session_id), Some(title), Some(store)) = (
        app.root_session_id().map(str::to_owned),
        derived_title,
        app.session_store().cloned(),
    ) {
        let id_for_db = session_id.clone();
        let title_for_db = title.clone();
        let updated = with_session_store(&store, move |s| -> Result<bool, SessionError> {
            let Some(record) = s.get_session(&id_for_db)? else {
                return Ok(false);
            };
            if is_placeholder_session_title(&record.title) {
                s.update_title(&id_for_db, &title_for_db)?;
                Ok(true)
            } else {
                Ok(false)
            }
        })
        .await;
        match updated {
            Ok(true) => update_peer_session_handle(app, &session_id, Some(title)),
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %err,
                    "failed to update interactive session title"
                );
            }
        }
    }
    let cancel = CancellationToken::new();
    let detach = DetachHandle::new();
    app.set_active_detach(Some(detach.clone()));
    active_turn.cancel = Some(cancel.clone());
    active_turn.detach = Some(detach.clone());
    active_turn.peer_steering_injected = 0;
    active_turn.compacted = false;
    active_turn.active_tool_calls.clear();
    active_turn.reset_model_turn();
    host.refresh_catalog_if_changed(app);
    active_turn.stream = Some(host.start_turn(messages, rx, cancel, detach, origin));
    if tx.is_closed() {
        app.set_active_steering(None);
        active_turn.steering = None;
    } else {
        app.set_active_steering(Some(tx.clone()));
        active_turn.steering = Some(tx);
    }
    app.set_root_busy(true);
}

pub(in crate::runner) async fn persist_agent_turn_messages(
    agent: &Agent,
    messages: &[Message],
    persisted_prefix_len: usize,
    compacted: bool,
) -> Result<(), String> {
    let Some((store, session_id)) = agent.session() else {
        return Ok(());
    };
    let store = Arc::clone(store);
    let session_id = session_id.to_owned();
    let messages = messages.to_vec();
    with_session_store(&store, move |s| {
        s.append_turn_messages(&session_id, &messages, persisted_prefix_len, compacted)
    })
    .await
    .map_err(|err| err.to_string())
}

pub(super) fn handle_steer_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    message: SteeringMessage,
    mode: SteeringMode,
) {
    if ctx.host.send_daemon_steering(message.clone(), mode) {
        return;
    }
    if let Some(ref tx) = ctx.state.active_turn.steering
        && tx.send(message, mode).is_err()
    {
        ctx.app
            .push_system_message("failed to send steering message: agent turn ended");
    }
}

pub(super) fn start_btw_question<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    question: &str,
    active_btw: &mut ActiveBtw,
    host: &mut H,
) {
    if app.has_active_permission_overlay() {
        app.notify_permission_pending();
        return;
    }
    active_btw.cancel_and_clear();
    let cancel = CancellationToken::new();
    let history = app.messages().to_vec();
    match host.start_ephemeral_fork(history, question.to_owned(), cancel.clone()) {
        Ok(stream) => {
            app.open_side_question(question);
            active_btw.cancel = Some(cancel);
            active_btw.stream = Some(stream);
        }

        Err(err) => {
            app.push_system_message(format!("side question failed: {err}"));
        }
    }
}

pub(super) async fn handle_open_side_chat<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    topic: Option<&str>,
    session_id: Option<&str>,
) {
    if let Some(target_id) = session_id {
        open_persisted_side_chat(ctx, target_id).await;
        return;
    }

    let title = topic.unwrap_or("Side chat").to_owned();
    let current_id = ctx.app.session_id().map(ToOwned::to_owned);
    let fork_result = if let Some(ref current_id) = current_id {
        Some(
            ctx.host
                .fork_session(Some(current_id), ForkPoint::Head, Some(&title), true)
                .await,
        )
    } else {
        None
    };

    match fork_result {
        Some(Ok(Some(forked))) => {
            close_previous_side_session(ctx, Some(&forked.record.id));
            let prefix_len = forked.messages.len();
            ctx.app
                .open_side_chat(Some(forked.record.id), title, forked.messages, prefix_len);
        }

        None | Some(Ok(None)) => {
            close_previous_side_session(ctx, None);
            let messages = ctx.app.messages().to_vec();
            let prefix_len = messages.len();
            ctx.app.open_side_chat(None, title, messages, prefix_len);
        }

        Some(Err(err)) => {
            ctx.app
                .push_system_message(format!("failed to open side chat: {err}"));
        }
    }
}

async fn open_persisted_side_chat<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    session_id: &str,
) {
    let Some(store) = ctx.app.session_store().cloned() else {
        ctx.app
            .push_system_message("Session persistence is disabled, cannot load side chat.");
        return;
    };
    let id = session_id.to_owned();
    let loaded = with_session_store(&store, move |guard| {
        let Some(record) = guard.get_session(&id).map_err(|err| err.to_string())? else {
            return Err(SessionError::NotFound { id }.to_string());
        };
        let (messages, has_summary) = guard
            .load_hydrated_active_history(&id)
            .map_err(|err| err.to_string())?;
        let prefix_len = match record.forked_from_seq {
            Some(fork_seq) => {
                let stored = guard.load_messages(&id).map_err(|err| err.to_string())?;
                let side_count = stored.iter().filter(|m| m.seq > fork_seq).count();
                messages.len().saturating_sub(side_count)
            }
            None => 0,
        };
        Ok((record.title, messages, prefix_len, has_summary))
    })
    .await;

    match loaded {
        Ok((raw_title, messages, prefix_len, has_summary)) => {
            close_previous_side_session(ctx, Some(session_id));
            let title = if raw_title.trim().is_empty() {
                "Side chat".to_owned()
            } else {
                raw_title
            };
            ctx.app.show_side_chat(SideChatState::new(
                Some(session_id.to_owned()),
                title,
                messages,
                prefix_len,
                has_summary,
            ));
        }

        Err(err) => {
            ctx.app
                .push_system_message(format!("failed to load side chat {session_id}: {err}"));
        }
    }
}

fn close_previous_side_session<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    next_session_id: Option<&str>,
) {
    ctx.state.active_side.cancel_and_clear();
    let Some(side) = ctx.app.side_chat() else {
        return;
    };
    let previous = side.session_id.clone();
    if previous.is_none() || previous.as_deref() != next_session_id {
        ctx.host.close_side_session(previous.as_deref());
    }
}

pub(super) async fn start_side_chat_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    prompt: String,
    active_side: &mut ActiveSideTurn,
    host: &mut H,
) {
    active_side.cancel_and_clear();
    let Some((history, session_id)) = app
        .side_chat()
        .map(|side| (side.messages.clone(), side.session_id.clone()))
    else {
        return;
    };
    let prefix_len = history.len();
    let cancel = CancellationToken::new();
    match host
        .start_side_turn(history, prompt, session_id, cancel.clone())
        .await
    {
        Ok(run) => {
            active_side.stream = Some(run.stream);
            active_side.cancel = Some(cancel);
            active_side.session_id = run.session_id;
            active_side.prefix_len = prefix_len;
        }

        Err(err) => {
            app.apply_side_chat_event(AgentEvent::Error(err));
        }
    }
}

pub(super) fn handle_cancel_task(
    app: &mut App,
    target: TaskId,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    match target {
        TaskId::Subagent(name) => {
            if let Some(team) = app.team() {
                _ = team.cancel_agent(&name);
            } else {
                app.report_task_cancel_error("team unavailable");
            }
        }

        TaskId::Plugin {
            plugin_name,
            task_id,
        } => {
            let Some(client) = app.plugin_by_name(&plugin_name) else {
                tracing::warn!(
                    plugin = %plugin_name,
                    task_id = %task_id,
                    "cannot cancel plugin task: plugin not found"
                );
                app.report_task_cancel_error(format!(
                    "Failed to cancel task: plugin `{plugin_name}` unavailable"
                ));
                return;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                if let Err(err) = client.cancel_task(&task_id).await {
                    tracing::warn!(
                        plugin = %plugin_name,
                        task_id = %task_id,
                        error = %err,
                        "failed to cancel plugin background task"
                    );
                    _ = tx.send(BackgroundEvent::TaskCancelNotice(format!(
                        "Failed to cancel task: {err}"
                    )));
                }
            });
        }
    }
}

pub(in crate::runner) fn handle_send_subagent_message(app: &mut App, to: &str, body: &str) {
    let mailbox = app
        .mailbox()
        .cloned()
        .or_else(|| app.team().map(|team| std::sync::Arc::clone(team.mailbox())));
    let Some(mailbox) = mailbox else {
        app.push_notice(
            "subagent.message",
            NoticeSeverity::Error,
            "Mailbox unavailable.",
        );
        return;
    };
    if let Err(err) = mailbox.send(ROOT_PEER_ID, to, body) {
        app.push_notice(
            "subagent.message",
            NoticeSeverity::Error,
            format!("Failed to send message: {err}"),
        );
        return;
    }
    app.record_sent_subagent_message(to, body);
}

pub(super) async fn handle_side_list(app: &mut App) {
    let Some(store) = app.session_store().cloned() else {
        app.push_system_message("Session persistence is disabled, cannot list side chats.");
        return;
    };
    let Some(current_id) = app.session_id().map(ToOwned::to_owned) else {
        app.push_system_message("No side chats for this session.");
        return;
    };
    let children =
        with_session_store(&store, move |guard| guard.list_child_sessions(&current_id)).await;
    match children {
        Ok(list) if list.is_empty() => {
            app.push_system_message("No side chats for this session.");
        }

        Ok(list) => {
            app.open_side_chat_list(&list);
        }

        Err(err) => {
            app.push_system_message(format!("failed to list side chats: {err}"));
        }
    }
}

pub(super) async fn handle_list_peers(app: &mut App) {
    let Some(mailbox) = app.mailbox().cloned() else {
        app.push_system_message("Peer messaging is not active in this session.");
        return;
    };
    let peer_list = mailbox.list_all_peers().await;
    if peer_list.local.is_empty() && peer_list.sessions.is_empty() {
        app.push_system_message("No active peers or other running ox sessions.");
        return;
    }

    let mut lines = Vec::new();
    if !peer_list.local.is_empty() {
        lines.push("**In-process peers**".to_owned());
        for peer in &peer_list.local {
            lines.push(format!("- `{peer}`"));
        }
    }
    if !peer_list.sessions.is_empty() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push("**Live ox sessions**".to_owned());
        for session in &peer_list.sessions {
            let mut details = Vec::new();
            if let Some(name) = session.repo_name() {
                details.push(format!("repo `{name}`"));
            }
            details.push(format!("cwd `{}`", session.cwd.display()));
            details.push(format!("pid {}", session.pid));
            let details = details.join(", ");
            let peer_id = session.peer_id();
            let title = session
                .title
                .as_deref()
                .map(|title| format!(" ({title})"))
                .unwrap_or_default();
            lines.push(format!("- `{peer_id}` ({details}){title}"));
        }
    }
    app.open_overlay(Overlay::info("Peers", lines.join("\n"), false));
}
