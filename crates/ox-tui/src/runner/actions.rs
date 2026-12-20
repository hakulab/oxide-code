//! [`AppAction`] execution and background task helpers for the TUI runner.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::Result;
use ox_core::agent::{
    Agent, AgentEvent, CancellationToken, SteeringMessage, SteeringMode, SteeringReceiver,
    SteeringSender, steering_channel,
};
use ox_core::client::ReasoningEffort;
use ox_core::compaction::{CompactionError, CompactionTrigger, format_nothing_to_compact};
use ox_core::config::MODEL_SWITCHING_UNAVAILABLE_MESSAGE;
use ox_core::mailbox::{PeerMessage, ROOT_PEER_ID};
use ox_core::message::Message;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    PluginCommandOutputMode, PluginError, PromptSectionsParams, RPC_METHOD_NOT_FOUND,
};
use ox_core::session::{ForkPoint, RewindTarget, SessionError, generate_session_id};
use ox_core::subagent::{ConfigModelResolver, ModelResolver as _};
use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use super::recap::{RECAP_NOTICE_KEY, build_recap_params, current_unix_ms, is_session_older_than};
use super::{
    ActiveBackgroundOp, ActiveBtw, ActivePluginLoad, ActiveSideTurn, ActiveTurn, BackgroundEvent,
    ClipboardPasteOutcome, CompactOutcome, CompactResult, DiffRefreshOutcome, DoctorRunOutcome,
    EditorOutcome, LoopContext, LoopControl, ModelSwitchOutcome, PluginCommandOutcome,
    PluginLoadOutcome, PluginReloadOutcome, PreparedPluginPayload, RecapOutcome, RunnerHost,
    ServiceRestartOutcome, ServiceRestartTaskOutcome, ShellCommandOutcome, SinglePluginPayload,
    SinglePluginReloadOutcome, SinglePluginTaskOutcome, TurnPersistence, prune_injected_peer_mail,
    reconcile_persisted_history_after_incomplete_turn, reload_plugins_in_place,
};
use crate::app::{
    App, AppAction, BUSY_COMMAND_NOTICE_KEY, CodeBlockId, EFFORT_SWITCH_NOTICE_KEY, FullscreenMode,
    MODEL_NOTICE_TTL, MODEL_SWITCH_NOTICE_KEY, PluginLoadKind, SESSION_ARCHIVE_NOTICE_KEY,
    SideChatState, TaskId, with_session_store,
};
use crate::clipboard::{ClipboardContent, copy_to_clipboard, read_clipboard};
use crate::diff::{DiffScope, load_diff_snapshot};
use crate::notices::{Notice, NoticeSeverity};
use crate::render::plugin_view_types::CachedPluginView;
use crate::transcript::text_line_and_byte_counts;

pub(super) const MAX_SHELL_OUTPUT_BYTES: usize = 64 * 1024;
const CLIPBOARD_NOTICE_TTL: Duration = Duration::from_secs(4);
const CLIPBOARD_COPY_NOTICE_KEY: &str = "clipboard.copy";
const SESSION_CLEAR_NOTICE_KEY: &str = "session.clear";
const SESSION_FORK_NOTICE_KEY: &str = "session.fork";
const SESSION_RESUME_NOTICE_KEY: &str = "session.resume";
const SESSION_REWIND_NOTICE_KEY: &str = "session.rewind";

pub(super) async fn handle_app_action<B, H>(
    action: AppAction,
    ctx: &mut LoopContext<'_, B, H>,
) -> Result<LoopControl>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    match action {
        AppAction::Submit { text, attachments } => handle_submit_action(ctx, text, attachments),
        AppAction::Steer { message, mode } => handle_steer_action(ctx, message, mode),
        AppAction::AskSideQuestion(question) => {
            start_btw_question(ctx.app, &question, &mut ctx.state.active_btw, ctx.host);
        }
        AppAction::CancelSideQuestion => ctx.state.active_btw.cancel_and_clear(),
        AppAction::Rewind {
            turn_index,
            prefill,
        } => handle_rewind_action(ctx, turn_index, prefill),
        AppAction::OpenEditor => handle_open_editor(ctx)?,
        AppAction::Clear => handle_clear_action(ctx),
        AppAction::ClearScreen => ctx.terminal.clear()?,
        AppAction::Fork {
            turn_index,
            prefill,
        } => handle_fork_action(ctx, turn_index, prefill),
        AppAction::OpenSideChat { topic, session_id } => handle_open_side_chat(
            ctx.app,
            topic.as_deref(),
            session_id.as_deref(),
            &mut ctx.state.active_side,
            ctx.host,
        ),
        AppAction::SubmitSideChat { prompt } => {
            start_side_chat_turn(ctx.app, prompt, &mut ctx.state.active_side, ctx.host);
        }
        AppAction::CancelSideChat => ctx.state.active_side.cancel_and_clear(),
        AppAction::RefreshDiff {
            scope,
            generation,
            manual,
        } => spawn_diff_refresh(ctx.app, scope, generation, manual, &ctx.state.background_tx),
        AppAction::CancelTask(task_id) => {
            handle_cancel_task(ctx.app, task_id, &ctx.state.background_tx);
        }
        AppAction::SendSubagentMessage { to, body } => {
            handle_send_subagent_message(ctx.app, &to, &body);
        }
        AppAction::ListSideChats => handle_side_list(ctx.app),
        AppAction::ListPeers => handle_list_peers(ctx.app).await,
        AppAction::ArchiveSession => handle_archive_session_action(ctx),
        AppAction::SwitchSession(id) => handle_switch_session_action(ctx, &id),
        AppAction::ForkSession {
            session_id,
            at,
            title,
        } => handle_fork_session_action(ctx, &session_id, at, title.as_deref()),
        AppAction::Compact(focus) => handle_compact_action(ctx, focus),
        AppAction::RequestRecap { manual } => handle_recap_action(ctx, manual),
        AppAction::RunShell { command, inject } => handle_run_shell_action(ctx, command, inject),
        AppAction::CopyToClipboard(text) => copy_and_report(ctx.app, &text, None),
        AppAction::CopyCodeBlock { block, text } => copy_and_report(ctx.app, &text, Some(block)),
        AppAction::PasteClipboard => spawn_clipboard_paste(&ctx.state.background_tx),
        AppAction::WriteFile { path, content } => write_file_and_report(ctx.app, &path, &content),
        AppAction::InvokePluginCommand {
            plugin,
            command,
            args,
        } => handle_invoke_plugin_action(ctx, plugin, command, args),
        AppAction::ReloadPlugins => handle_reload_plugins(ctx),
        AppAction::ReloadPlugin(name) => handle_reload_plugin(ctx, name),
        AppAction::RestartPluginService { plugin, service } => {
            handle_restart_plugin_service(ctx, plugin, service);
        }
        AppAction::RunDoctor { generation } => handle_run_doctor(ctx, generation),
        AppAction::SwitchModel(target) => handle_switch_model(ctx, &target),
        AppAction::SetReasoningEffort(requested) => handle_set_reasoning_effort(ctx, requested),
        AppAction::SetSessionMode(mode) => ctx.host.set_session_mode(mode),
        AppAction::InterruptTurn => {
            handle_interrupt_turn(
                ctx.app,
                &mut ctx.state.turn_persistence,
                &mut ctx.state.active_turn,
                &mut ctx.state.active_manual_compact,
            );
        }
        AppAction::Suspend => handle_suspend_action(ctx)?,
        AppAction::Quit => return Ok(handle_quit_action(ctx)),
    }

    Ok(LoopControl::Continue)
}

fn handle_submit_action<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
    text: String,
    attachments: Vec<ox_core::message::ContentBlock>,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);
    if ctx.app.is_loading_plugins() {
        ctx.app.queue_pending_submit(text, attachments);
    } else {
        let messages = ctx.app.submit_user_message(text, attachments);
        start_agent_turn(ctx.app, messages, &mut ctx.state.active_turn, ctx.host);
    }
}

fn start_agent_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    messages: Vec<Message>,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) {
    let (tx, rx) = steering_channel();
    if let Some(mailbox) = app.mailbox() {
        mailbox.rebind_and_replay(ROOT_PEER_ID, tx.clone());
    }
    start_agent_turn_with_channel(app, messages, tx, rx, active_turn, host);
}

pub(super) fn start_mailbox_turn<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    pending: &[PeerMessage],
    active_turn: &mut ActiveTurn,
    host: &mut H,
) {
    let (tx, rx) = steering_channel();
    if let Some(mailbox) = app.mailbox() {
        mailbox.rebind_and_replay(ROOT_PEER_ID, tx.clone());
    }
    let prompt = PeerMessage::format_messages_for_agent(pending);
    let messages = app.submit_user_message(prompt, Vec::new());
    start_agent_turn_with_channel(app, messages, tx, rx, active_turn, host);
}

fn start_agent_turn_with_channel<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    messages: Vec<Message>,
    tx: SteeringSender,
    rx: SteeringReceiver,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) {
    let cancel = CancellationToken::new();
    app.set_active_steering(Some(tx.clone()));
    active_turn.steering = Some(tx);
    active_turn.cancel = Some(cancel.clone());
    active_turn.peer_steering_injected = 0;
    active_turn.compacted = false;
    active_turn.active_tool_calls.clear();
    active_turn.reset_model_turn();
    active_turn.stream = Some(host.start_turn(messages, rx, cancel));
}

pub(super) fn persist_agent_turn_messages(
    agent: &Agent,
    messages: &[Message],
    persisted_prefix_len: usize,
    compacted: bool,
) -> Result<(), String> {
    let Some((store, session_id)) = agent.session() else {
        return Ok(());
    };
    with_session_store(store, |s| {
        s.append_turn_messages(session_id, messages, persisted_prefix_len, compacted)
    })
}

fn handle_steer_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    message: SteeringMessage,
    mode: SteeringMode,
) {
    if let Some(ref tx) = ctx.state.active_turn.steering
        && tx.send(message, mode).is_err()
    {
        ctx.app
            .push_system_message("failed to send steering message: agent turn ended");
    }
}

fn start_btw_question<B: Backend, H: RunnerHost<B>>(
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

fn handle_rewind_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    turn_index: usize,
    prefill: bool,
) {
    if !guard_no_active_turn(ctx, "rewind") {
        return;
    }
    let needs_store_rewind = match (
        ctx.app.rewind_turn_message_index(turn_index),
        effective_persisted_prefix_len(ctx.app, ctx.state.turn_persistence),
    ) {
        (Some(msg_idx), Some(persisted_len)) => msg_idx < persisted_len,
        _ => true,
    };
    if needs_store_rewind && let Err(err) = ctx.host.on_rewind(turn_index) {
        ctx.app.push_notice(
            SESSION_REWIND_NOTICE_KEY,
            NoticeSeverity::Error,
            format!("Failed to rewind session: {err}"),
        );
        return;
    }
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);
    if ctx.app.apply_rewind(turn_index, prefill).is_some() {
        ctx.host.reset_context_fill();
    }
    ctx.state
        .turn_persistence
        .clamp_to(ctx.app.messages().len());
}

fn effective_persisted_prefix_len(app: &App, turn_persistence: TurnPersistence) -> Option<usize> {
    let base = turn_persistence.prefix_len();
    if !turn_persistence.has_unsaved_turn() {
        return Some(base);
    }
    let (Some(store), Some(session_id)) = (app.session_store(), app.session_id()) else {
        return Some(base);
    };
    with_session_store(store, |s| {
        Ok::<_, SessionError>(s.load_active_messages(session_id)?.len())
    })
    .ok()
    .map(|store_len| base.max(store_len))
}

fn guard_no_active_turn<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    action_label: &str,
) -> bool {
    let reason = if ctx.state.active_turn.stream.is_some() || ctx.app.is_busy() {
        "the agent is busy"
    } else if ctx.app.pending_submit().is_some() {
        "a prompt is queued"
    } else {
        return true;
    };
    ctx.app.push_notice(
        BUSY_COMMAND_NOTICE_KEY,
        NoticeSeverity::Warn,
        format!("Cannot {action_label} while {reason}."),
    );
    false
}

pub(super) fn rewind_agent_session(agent: &mut Agent, turn_index: usize) -> Result<(), String> {
    if let Some((store, session_id)) = agent.session() {
        with_session_store(store, |s| {
            s.rewind(session_id, RewindTarget::BeforeActiveUserTurn(turn_index))
                .map(|_| ())
        })?;
    }
    agent.reset_context_fill();
    Ok(())
}

fn handle_open_editor<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) -> Result<()> {
    match ctx
        .host
        .open_editor(ctx.terminal, &ctx.app.expanded_input())?
    {
        EditorOutcome::Updated(edited) => ctx.app.set_input(edited),
        EditorOutcome::Failed(err) => {
            ctx.app.push_system_message(format!("editor failed: {err}"));
        }
    }
    Ok(())
}

fn handle_clear_action<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) {
    if !guard_no_active_turn(ctx, "clear transcript") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_CLEAR_NOTICE_KEY, "clearing") {
        return;
    }
    let new_id = match start_fresh_session(ctx) {
        Ok(id) => id,
        Err(err) => {
            ctx.app.push_notice(
                SESSION_CLEAR_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Failed to clear session: {err}"),
            );
            return;
        }
    };
    ctx.host.reset_context_fill();
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);
    ctx.state.turn_persistence.reset(0);
    ctx.app.clear_transcript();
    if let Some(new_id) = new_id {
        ctx.app.clear_permission_cache();
        sync_peer_session_metadata(ctx.app, &new_id, None);
        ctx.app.set_session_id(new_id);
        let prefix = ctx.app.command_prefix();
        ctx.app.push_notice(
            SESSION_CLEAR_NOTICE_KEY,
            NoticeSeverity::Info,
            format!("Started a new session. Use {prefix}resume to reopen the previous session."),
        );
    }
}

fn retry_unsaved_turn_before_transition<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    notice_key: &'static str,
    action_gerund: &str,
) -> bool {
    let Some(compacted) = ctx.state.turn_persistence.unsaved_compacted() else {
        return true;
    };
    if ctx.app.messages().len() <= ctx.state.turn_persistence.prefix_len() {
        return true;
    }
    match ctx.host.persist_turn_messages(
        ctx.app.messages(),
        ctx.state.turn_persistence.prefix_len(),
        compacted,
    ) {
        Ok(()) => {
            ctx.state.turn_persistence.reset(ctx.app.messages().len());
            true
        }
        Err(err) => {
            ctx.app.push_notice(
                notice_key,
                NoticeSeverity::Error,
                format!("Failed to persist session before {action_gerund}: {err}"),
            );
            false
        }
    }
}

fn start_fresh_session<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
) -> std::result::Result<Option<String>, String> {
    let Some(store) = ctx.app.session_store().cloned() else {
        return Ok(None);
    };
    let new_id = generate_session_id();
    let model = ctx.app.model().to_owned();
    let working_dir = ctx.app.cwd().unwrap_or(".").to_owned();
    with_session_store(&store, |s| {
        s.create_session(&new_id, "Untitled", &model, &working_dir)
    })?;
    if let Err(err) = ctx.host.switch_session(&new_id) {
        _ = with_session_store(&store, |s| s.delete_session(&new_id));
        return Err(err.to_string());
    }
    Ok(Some(new_id))
}

fn handle_fork_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    turn_index: Option<usize>,
    prefill: Option<String>,
) {
    if !guard_no_active_turn(ctx, "fork session") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_FORK_NOTICE_KEY, "forking") {
        return;
    }
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);
    if let Some(len) = fork_and_switch_session(
        ctx.app,
        None,
        turn_index.map_or(ForkPoint::Head, ForkPoint::ActiveUserTurn),
        None,
        turn_index.is_some(),
        ctx.host,
    ) {
        ctx.state.turn_persistence.reset(len);
        if let Some(text) = prefill {
            ctx.app.set_input(text);
        }
    }
}

fn handle_open_side_chat<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    topic: Option<&str>,
    session_id: Option<&str>,
    active_side: &mut ActiveSideTurn,
    host: &mut H,
) {
    active_side.cancel_and_clear();

    if let Some(target_id) = session_id {
        open_persisted_side_chat(app, target_id);
        return;
    }

    let title = topic.unwrap_or("Side chat").to_owned();
    let fork_result = app
        .session_id()
        .map(ToOwned::to_owned)
        .map(|current_id| host.fork_session(Some(&current_id), ForkPoint::Head, Some(&title)));

    match fork_result {
        Some(Ok(Some(forked))) => {
            let prefix_len = forked.messages.len();
            app.open_side_chat(Some(forked.record.id), title, forked.messages, prefix_len);
        }

        None | Some(Ok(None)) => {
            let messages = app.messages().to_vec();
            let prefix_len = messages.len();
            app.open_side_chat(None, title, messages, prefix_len);
        }

        Some(Err(err)) => {
            app.push_system_message(format!("failed to open side chat: {err}"));
        }
    }
}

fn open_persisted_side_chat(app: &mut App, session_id: &str) {
    let Some(store) = app.session_store().cloned() else {
        app.push_system_message("Session persistence is disabled, cannot load side chat.");
        return;
    };
    let loaded = with_session_store(&store, |guard| {
        let Some(record) = guard
            .get_session(session_id)
            .map_err(|err| err.to_string())?
        else {
            return Err(SessionError::NotFound {
                id: session_id.to_owned(),
            }
            .to_string());
        };
        let (messages, has_summary) = guard
            .load_hydrated_active_history(session_id)
            .map_err(|err| err.to_string())?;
        let prefix_len = match record.forked_from_seq {
            Some(fork_seq) => {
                let stored = guard
                    .load_messages(session_id)
                    .map_err(|err| err.to_string())?;
                let side_count = stored.iter().filter(|m| m.seq > fork_seq).count();
                messages.len().saturating_sub(side_count)
            }
            None => 0,
        };
        Ok((record.title, messages, prefix_len, has_summary))
    });

    match loaded {
        Ok((raw_title, messages, prefix_len, has_summary)) => {
            let title = if raw_title.trim().is_empty() {
                "Side chat".to_owned()
            } else {
                raw_title
            };
            app.show_side_chat(SideChatState::new(
                Some(session_id.to_owned()),
                title,
                messages,
                prefix_len,
                has_summary,
            ));
        }

        Err(err) => {
            app.push_system_message(format!("failed to load side chat {session_id}: {err}"));
        }
    }
}

fn start_side_chat_turn<B: Backend, H: RunnerHost<B>>(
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
    match host.start_side_turn(history, prompt, session_id, cancel.clone()) {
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

pub(super) fn spawn_diff_refresh(
    app: &App,
    scope: DiffScope,
    generation: u64,
    manual: bool,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    let cwd = app
        .cwd()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = match cwd {
            Some(dir) => load_diff_snapshot(&dir, scope).await,
            None => Err("working directory is unavailable".to_owned()),
        };
        _ = tx.send(BackgroundEvent::DiffRefresh(DiffRefreshOutcome {
            generation,
            manual,
            result,
        }));
    });
}

fn handle_cancel_task(app: &mut App, target: TaskId, tx: &mpsc::UnboundedSender<BackgroundEvent>) {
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

fn handle_send_subagent_message(app: &mut App, to: &str, body: &str) {
    let mailbox = app
        .mailbox()
        .cloned()
        .or_else(|| app.team().map(|team| std::sync::Arc::clone(team.mailbox())));
    let Some(mailbox) = mailbox else {
        app.set_task_preview_notice("mailbox unavailable");
        return;
    };
    match mailbox.send(ROOT_PEER_ID, to, body) {
        Ok(_) => app.set_task_preview_notice(format!("Sent message to {to}")),
        Err(err) => app.set_task_preview_notice(format!("Failed to send message: {err}")),
    }
}

fn handle_side_list(app: &mut App) {
    let Some(store) = app.session_store().cloned() else {
        app.push_system_message("Session persistence is disabled, cannot list side chats.");
        return;
    };
    let Some(current_id) = app.session_id().map(ToOwned::to_owned) else {
        app.push_system_message("Session persistence is disabled, cannot list side chats.");
        return;
    };
    let children = with_session_store(&store, |guard| guard.list_child_sessions(&current_id));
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

async fn handle_list_peers(app: &mut App) {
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
    app.push_markdown_message(lines.join("\n"));
}

fn handle_archive_session_action<B: Backend, H: RunnerHost<B>>(ctx: &mut LoopContext<'_, B, H>) {
    if !guard_no_active_turn(ctx, "archive session") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_ARCHIVE_NOTICE_KEY, "archiving") {
        return;
    }
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);

    let (Some(store), Some(session_id)) = (
        ctx.app.session_store().cloned(),
        ctx.app.session_id().map(str::to_owned),
    ) else {
        ctx.app.push_notice(
            SESSION_ARCHIVE_NOTICE_KEY,
            NoticeSeverity::Warn,
            "No persisted session to archive.",
        );
        return;
    };

    if let Err(err) = with_session_store(&store, |s| s.archive_session(&session_id)) {
        ctx.app.push_notice(
            SESSION_ARCHIVE_NOTICE_KEY,
            NoticeSeverity::Error,
            format!("Failed to archive session: {err}"),
        );
        return;
    }

    let new_id = match start_fresh_session(ctx) {
        Ok(Some(new_id)) => new_id,
        Ok(None) => return,
        Err(err) => {
            ctx.app.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Archived session, but failed to start a new session: {err}"),
            );
            return;
        }
    };

    ctx.app.clear_pending_compact();
    ctx.app.clear_permission_cache();
    ctx.app.reset_usage_context();
    ctx.app.set_session_id(new_id.clone());
    ctx.app.replace_transcript_from_messages(Vec::new());
    ctx.state.turn_persistence.reset(0);
    sync_peer_session_metadata(ctx.app, &new_id, None);
    ctx.app.push_notice(
        SESSION_ARCHIVE_NOTICE_KEY,
        NoticeSeverity::Info,
        "Archived session and started a new session.",
    );
}

fn handle_switch_session_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    session_id: &str,
) {
    if !guard_no_active_turn(ctx, "resume session") {
        return;
    }
    if ctx
        .app
        .side_chat()
        .and_then(|side| side.session_id.as_deref())
        == Some(session_id)
    {
        let prefix = ctx.app.command_prefix();
        ctx.app.push_notice(
            SESSION_RESUME_NOTICE_KEY,
            NoticeSeverity::Warn,
            format!("Close the side chat with {prefix}side close before resuming this session."),
        );
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_RESUME_NOTICE_KEY, "resuming") {
        return;
    }
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);
    let resumed_updated_at = session_updated_at(ctx.app, session_id);
    if !handle_switch_session(ctx.app, session_id, &mut |sid| ctx.host.switch_session(sid)) {
        return;
    }
    ctx.state.turn_persistence.reset(ctx.app.messages().len());
    ctx.app
        .record_activity(tokio::time::Instant::now().into_std());
    if let (Some(threshold), Some(updated_at)) = (
        ctx.app.tui_config().recap.effective_idle_duration(),
        resumed_updated_at,
    ) && !ctx.app.messages().is_empty()
        && is_session_older_than(updated_at, current_unix_ms(), threshold)
    {
        ctx.app.mark_recapped_this_window();
        spawn_recap(
            ctx.app,
            &mut ctx.state.active_recap,
            ctx.host,
            &ctx.state.background_tx,
            false,
        );
    }
}

fn session_updated_at(app: &App, session_id: &str) -> Option<i64> {
    let store = app.session_store()?;
    with_session_store(store, |guard| {
        guard
            .get_session(session_id)
            .map_err(|err| err.to_string())
            .map(|opt| opt.map(|record| record.updated_at))
    })
    .ok()
    .flatten()
}

pub(super) fn handle_switch_session<W>(
    app: &mut App,
    session_id: &str,
    switch_session: &mut W,
) -> bool
where
    W: FnMut(&str) -> Result<(Vec<Message>, bool)>,
{
    match switch_session(session_id) {
        Ok((messages, has_summary)) => {
            app.clear_pending_compact();
            app.clear_permission_cache();
            app.reset_usage_context();
            app.set_session_id(session_id.to_owned());
            app.replace_transcript_from_messages_with_compaction(messages, has_summary);
            sync_peer_session_metadata(app, session_id, None);
            app.push_system_message(format!("Resumed session {session_id}"));
            true
        }
        Err(err) => {
            app.push_system_message(format!("failed to resume session {session_id}: {err}"));
            false
        }
    }
}

pub(super) fn switch_agent_session(
    agent: &mut Agent,
    session_id: &str,
) -> Result<(Vec<Message>, bool)> {
    let Some((store, _)) = agent.session() else {
        return Err(SessionError::NotFound {
            id: session_id.to_owned(),
        }
        .into());
    };
    let history = {
        let guard = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.get_session(session_id)?.is_none() {
            return Err(SessionError::NotFound {
                id: session_id.to_owned(),
            }
            .into());
        }
        guard.load_hydrated_active_history(session_id)?
    };
    agent.set_session_id(session_id);
    Ok(history)
}

fn handle_fork_session_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    session_id: &str,
    at: ForkPoint,
    title: Option<&str>,
) {
    if !guard_no_active_turn(ctx, "fork session") {
        return;
    }
    if !retry_unsaved_turn_before_transition(ctx, SESSION_FORK_NOTICE_KEY, "forking") {
        return;
    }
    ctx.state.active_idle_compact.cancel_and_clear();
    cancel_active_recap(ctx.app, &mut ctx.state.active_recap);
    if let Some(len) = handle_fork_session(ctx.app, session_id, at, title, ctx.host) {
        ctx.state.turn_persistence.reset(len);
    }
}

pub(super) fn handle_fork_session<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    source_id: &str,
    at: ForkPoint,
    title: Option<&str>,
    host: &mut H,
) -> Option<usize> {
    fork_and_switch_session(app, Some(source_id), at, title, true, host)
}

fn fork_and_switch_session<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    source_id: Option<&str>,
    at: ForkPoint,
    title: Option<&str>,
    replace_messages: bool,
    host: &mut H,
) -> Option<usize> {
    match host.fork_session(source_id, at, title) {
        Ok(Some(forked)) => {
            let new_id = forked.record.id;
            let new_title = (!forked.record.title.trim().is_empty()).then_some(forked.record.title);
            match host.switch_session(&new_id) {
                Ok((messages, has_summary)) => {
                    let persisted_len = messages.len();
                    app.clear_pending_compact();
                    app.clear_permission_cache();
                    app.set_session_id(&new_id);
                    if replace_messages {
                        app.reset_usage_context();
                        app.replace_transcript_from_messages_with_compaction(messages, has_summary);
                    } else if let Some(parent_id) = forked.record.parent_session_id.as_deref() {
                        app.refresh_leading_compaction_summary(parent_id, &new_id);
                    }
                    sync_peer_session_metadata(app, &new_id, new_title);
                    let notice = match (source_id, title, at) {
                        (Some(_), Some(fork_title), ForkPoint::BeforeCompaction(_)) => {
                            format!("Forked '{fork_title}' -> {new_id}")
                        }
                        (Some(source_id), _, _) => {
                            format!("Forked session {source_id} -> {new_id}")
                        }
                        (None, _, _) => format!("Forked session -> {new_id}"),
                    };
                    app.push_system_message(notice);
                    Some(persisted_len)
                }

                Err(err) => {
                    app.push_system_message(format!(
                        "forked session {new_id}, but failed to switch: {err}"
                    ));
                    None
                }
            }
        }

        Ok(None) => {
            let notice = match source_id {
                Some(source_id) => {
                    format!("failed to fork session {source_id}: session persistence is disabled")
                }
                None => "Session persistence is disabled, cannot fork.".to_owned(),
            };
            app.push_system_message(notice);
            None
        }

        Err(err) => {
            let notice = match source_id {
                Some(source_id) => format!("failed to fork session {source_id}: {err}"),
                None => format!("fork failed: {err}"),
            };
            app.push_system_message(notice);
            None
        }
    }
}

fn sync_peer_session_metadata(app: &mut App, session_id: &str, title: Option<String>) {
    let resolved_title = title.or_else(|| {
        let store = app.session_store()?;
        let guard = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get_session(session_id)
            .ok()
            .flatten()
            .map(|record| record.title)
            .filter(|title| !title.trim().is_empty())
    });
    if let Some(handle) = app.peer_handle_mut()
        && let Err(err) = handle.update_session(session_id, resolved_title)
    {
        tracing::warn!(
            session_id = %session_id,
            error = %err,
            "failed to sync peer session metadata"
        );
    }
}

fn handle_compact_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    focus: Option<String>,
) {
    ctx.state.active_idle_compact.cancel_and_clear();
    spawn_manual_compact(
        ctx.app,
        &mut ctx.state.active_manual_compact,
        ctx.host,
        &ctx.state.background_tx,
        focus,
    );
}

fn spawn_manual_compact<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_manual_compact: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    focus: Option<String>,
) {
    if spawn_detached_compact(
        app,
        active_manual_compact,
        host,
        tx,
        CompactionTrigger::Manual,
        focus,
    ) {
        app.begin_manual_compaction();
    } else {
        apply_compact_result(
            app,
            Err(CompactionError::NothingToCompact),
            host.compaction_keep_recent_tokens(),
        );
    }
}

pub(super) fn apply_compact_result(app: &mut App, result: CompactResult, keep_recent_tokens: u64) {
    match result {
        Ok((messages, outcome)) => {
            app.apply_agent_event(AgentEvent::Compacted {
                before_messages: outcome.before_messages,
                after_messages: outcome.after_messages,
                summary_chars: outcome.summary.chars().count(),
                trigger: outcome.trigger,
                messages,
            });
        }

        Err(CompactionError::NothingToCompact) => {
            app.push_system_message(format_nothing_to_compact(keep_recent_tokens));
        }

        Err(err) => {
            app.push_system_message(format!("compaction failed: {err}"));
        }
    }
}

pub(super) fn spawn_idle_compact<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_idle_compact: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) {
    app.mark_idle_compacted();
    _ = spawn_detached_compact(
        app,
        active_idle_compact,
        host,
        tx,
        CompactionTrigger::Auto,
        None,
    );
}

fn spawn_detached_compact<B: Backend, H: RunnerHost<B>>(
    app: &App,
    active_op: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    trigger: CompactionTrigger,
    focus: Option<String>,
) -> bool {
    let (generation, cancel) = active_op.start();
    let Some(fut) = host.start_compact(app.messages().to_vec(), trigger, focus, cancel) else {
        active_op.cancel_and_clear();
        return false;
    };
    let manual = matches!(trigger, CompactionTrigger::Manual);
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Some(result) = fut.await {
            _ = tx.send(BackgroundEvent::Compact(CompactOutcome {
                generation,
                manual,
                result,
            }));
        }
    });
    true
}

pub(super) fn apply_compact_outcome<B: Backend, H: RunnerHost<B>>(
    outcome: CompactOutcome,
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    active_manual_compact: &mut ActiveBackgroundOp,
    active_idle_compact: &mut ActiveBackgroundOp,
    host: &mut H,
) {
    if outcome.manual {
        if !active_manual_compact.take_if_matching(outcome.generation) {
            return;
        }
        let pending_submit = match outcome.result {
            Ok(prepared) => {
                if prepared.matches_history(app.messages()) {
                    let mut messages = app.messages().to_vec();
                    let committed = host
                        .commit_compact(prepared, &mut messages)
                        .map(|compaction| (messages, compaction));
                    let compacted = committed.is_ok();
                    apply_compact_result(app, committed, host.compaction_keep_recent_tokens());
                    let pending = app.finish_manual_compaction();
                    if compacted {
                        turn_persistence.reset(app.messages().len());
                        host.sync_context_metadata(app);
                    }
                    pending
                } else {
                    app.finish_manual_compaction()
                }
            }
            Err(err) => {
                apply_compact_result(app, Err(err), host.compaction_keep_recent_tokens());
                app.finish_manual_compaction()
            }
        };
        if let Some(pending) = pending_submit
            && !app.is_busy()
        {
            let messages = app.submit_user_message(pending.text, pending.attachments);
            start_agent_turn(app, messages, active_turn, host);
        }
        return;
    }

    if !active_idle_compact.take_if_matching(outcome.generation)
        || app.is_busy()
        || matches!(app.fullscreen(), Some(FullscreenMode::Rewind(_)))
    {
        return;
    }
    match outcome.result {
        Ok(prepared) => {
            if !prepared.matches_history(app.messages()) {
                return;
            }
            let mut messages = app.messages().to_vec();
            match host.commit_compact(prepared, &mut messages) {
                Ok(compaction) => {
                    apply_compact_result(
                        app,
                        Ok((messages, compaction)),
                        host.compaction_keep_recent_tokens(),
                    );
                    turn_persistence.reset(app.messages().len());
                    host.sync_context_metadata(app);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to commit idle auto-compaction");
                }
            }
        }
        Err(CompactionError::NothingToCompact) => {}
        Err(err) => {
            tracing::warn!(error = %err, "idle auto-compaction failed");
        }
    }
}

fn handle_recap_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    manual: bool,
) {
    spawn_recap(
        ctx.app,
        &mut ctx.state.active_recap,
        ctx.host,
        &ctx.state.background_tx,
        manual,
    );
}

pub(super) fn spawn_recap<B: Backend, H: RunnerHost<B>>(
    app: &mut App,
    active_recap: &mut ActiveBackgroundOp,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    manual: bool,
) {
    if !manual && app.is_busy() {
        return;
    }
    if app.messages().is_empty() {
        if manual {
            app.push_system_message("Nothing to recap yet.");
        }
        return;
    }
    let params = build_recap_params(app.messages(), app.session_id(), &app.tui_config().recap);
    let (generation, cancel) = active_recap.start();
    let Some(fut) = host.start_complete(params, cancel) else {
        cancel_active_recap(app, active_recap);
        if manual {
            app.push_system_message("Recap is unavailable for this host.");
        }
        return;
    };
    if manual {
        app.notices_mut().upsert(Notice::new(
            RECAP_NOTICE_KEY,
            NoticeSeverity::Info,
            "Generating session recap...",
        ));
    }
    let tx = tx.clone();
    tokio::spawn(async move {
        if let Some(result) = fut.await {
            _ = tx.send(BackgroundEvent::Recap(RecapOutcome {
                generation,
                manual,
                result,
            }));
        }
    });
}

pub(super) fn cancel_active_recap(app: &mut App, active_recap: &mut ActiveBackgroundOp) {
    active_recap.cancel_and_clear();
    _ = app.notices_mut().remove(RECAP_NOTICE_KEY);
}

pub(super) fn apply_recap_outcome(
    outcome: RecapOutcome,
    app: &mut App,
    active_recap: &mut ActiveBackgroundOp,
) {
    if !active_recap.take_if_matching(outcome.generation) {
        return;
    }
    _ = app.notices_mut().remove(RECAP_NOTICE_KEY);
    if !outcome.manual && app.is_busy() {
        return;
    }
    match outcome.result {
        Ok(res) => {
            let trimmed = res.content.trim();
            if trimmed.is_empty() {
                if outcome.manual {
                    app.push_system_message("Recap returned an empty response.");
                }
            } else {
                app.push_recap_card(trimmed);
            }
        }
        Err(err) => {
            if outcome.manual {
                app.push_system_message(format!("recap failed: {err}"));
            } else {
                tracing::warn!(error = %err, "automatic on-return recap failed");
            }
        }
    }
}

fn handle_run_shell_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    command: String,
    inject: bool,
) {
    spawn_shell_command(
        ctx.app,
        &ctx.state.background_tx,
        ctx.state.shell_cancel.child_token(),
        command,
        inject,
    );
}

fn spawn_shell_command(
    app: &App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    cancel: CancellationToken,
    command: String,
    inject: bool,
) {
    let cwd = app.cwd().map(ToOwned::to_owned);
    let tx = tx.clone();
    tokio::spawn(async move {
        let (output, exit_code) =
            run_local_shell_command_with_cancel(&command, cwd.as_deref(), cancel).await;
        _ = tx.send(BackgroundEvent::ShellCommand(ShellCommandOutcome {
            command,
            output,
            exit_code,
            inject,
        }));
    });
}

#[cfg(test)]
pub(super) async fn run_local_shell_command(
    command: &str,
    cwd: Option<&str>,
) -> (String, Option<i32>) {
    let cancel = CancellationToken::new();
    run_local_shell_command_with_cancel(command, cwd, cancel).await
}

pub(super) async fn run_local_shell_command_with_cancel(
    command: &str,
    cwd: Option<&str>,
    cancel: CancellationToken,
) -> (String, Option<i32>) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = match ProcessGroupChild::spawn(&mut cmd) {
        Ok(child) => child,
        Err(err) => return (format!("failed to execute shell command: {err}"), None),
    };
    // Retain 4 extra bytes past the 64 KiB cap so a trailing multi-byte UTF-8 sequence is not
    // split before `floor_char_boundary` trims the combined output.
    match child
        .wait_with_bounded_output(None, None, Some(&cancel), MAX_SHELL_OUTPUT_BYTES + 4)
        .await
    {
        Ok(ProcessOutput::Completed(output)) => (
            format_shell_output(&output.stdout, &output.stderr),
            output.status.code(),
        ),
        Ok(ProcessOutput::Cancelled | ProcessOutput::TimedOut) => ("[cancelled]".to_owned(), None),
        Err(err) => (format!("failed to execute shell command: {err}"), None),
    }
}

pub(super) fn format_shell_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = Vec::with_capacity(stdout.len() + stderr.len());
    combined.extend_from_slice(stdout);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(stderr);
    }
    let decoded = String::from_utf8_lossy(&combined);
    let truncated = decoded.len() > MAX_SHELL_OUTPUT_BYTES;
    let slice = if truncated {
        &decoded[..decoded.floor_char_boundary(MAX_SHELL_OUTPUT_BYTES)]
    } else {
        decoded.as_ref()
    };
    let mut text = slice.trim_end().to_owned();
    if truncated {
        text.push_str("\n... [output truncated at 64 KiB]");
    }
    text
}

fn copy_and_report(app: &mut App, text: &str, copied_block: Option<CodeBlockId>) {
    copy_and_report_to(app, &mut io::stdout(), text, copied_block);
}

pub(super) fn copy_and_report_to<W: io::Write>(
    app: &mut App,
    writer: &mut W,
    text: &str,
    copied_block: Option<CodeBlockId>,
) {
    let (severity, msg) = match copy_to_clipboard(writer, text) {
        Ok(summary) => {
            if let Some(block) = copied_block {
                app.mark_code_block_copied(block);
            }
            let line_word = crate::pluralize(summary.lines, "line", "lines");
            let mut msg = format!(
                "Copied {} {line_word} ({} bytes) to clipboard",
                summary.lines, summary.bytes
            );
            let severity = if summary.exceeds_limit {
                msg.push_str(" (large payload may be truncated by terminal)");
                NoticeSeverity::Warn
            } else {
                NoticeSeverity::Info
            };
            (severity, msg)
        }

        Err(err) => (
            NoticeSeverity::Error,
            format!("failed to copy to clipboard: {err}"),
        ),
    };

    if app.fullscreen().is_some() {
        app.set_fullscreen_notice(severity, msg, CLIPBOARD_NOTICE_TTL);
    } else {
        app.notices_mut().upsert(
            Notice::new(CLIPBOARD_COPY_NOTICE_KEY, severity, msg)
                .with_default_action_hint()
                .queued_for(CLIPBOARD_NOTICE_TTL),
        );
    }
}

fn spawn_clipboard_paste(tx: &mpsc::UnboundedSender<BackgroundEvent>) {
    spawn_clipboard_paste_with(tx, read_clipboard);
}

pub(super) fn spawn_clipboard_paste_with<F>(tx: &mpsc::UnboundedSender<BackgroundEvent>, read_fn: F)
where
    F: FnOnce() -> Result<ClipboardContent> + Send + 'static,
{
    let tx = tx.clone();
    tokio::spawn(async move {
        let outcome = match tokio::task::spawn_blocking(read_fn).await {
            Ok(Ok(content)) => Ok(content),
            Ok(Err(err)) => Err(format!("{err:#}")),
            Err(err) => Err(err.to_string()),
        };
        _ = tx.send(BackgroundEvent::ClipboardPaste(outcome));
    });
}

pub(super) fn apply_clipboard_paste_outcome(app: &mut App, outcome: ClipboardPasteOutcome) {
    let side_focused = app.is_side_chat_focused();
    match outcome {
        Ok(ClipboardContent::Image { media_type, bytes }) => {
            if side_focused {
                app.push_side_system_message("Side chat does not support image attachments.");
            } else {
                app.attach_bytes(&bytes, media_type, None);
            }
        }

        Ok(ClipboardContent::Text(text)) => {
            app.handle_paste(text);
        }

        Err(err) => {
            let msg = format!("clipboard paste failed: {err}");
            if side_focused {
                app.push_side_system_message(msg);
            } else {
                app.push_system_message(msg);
            }
        }
    }
}

pub(super) fn write_file_and_report(app: &mut App, path: &Path, content: &str) {
    match ox_sys::fs::atomic_write_private(path, content) {
        Ok(()) => {
            let (lines, bytes) = text_line_and_byte_counts(content);
            let line_word = crate::pluralize(lines, "line", "lines");
            app.push_system_message(format!(
                "Exported {lines} {line_word} ({bytes} bytes) to {}",
                path.display()
            ));
        }

        Err(err) => {
            app.push_system_message(format!("failed to write {}: {err}", path.display()));
        }
    }
}

fn handle_invoke_plugin_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
    plugin: String,
    command: String,
    args: String,
) {
    spawn_plugin_command(
        ctx.app,
        &ctx.state.background_tx,
        plugin,
        command,
        args,
        ctx.state.terminal_size,
    );
}

pub(super) fn spawn_plugin_command(
    app: &mut App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
) {
    spawn_plugin_command_inner(app, tx, plugin, command, args, viewport, None);
}

pub(super) fn spawn_plugin_view_resize_refresh(
    app: &mut App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: u64,
) {
    spawn_plugin_command_inner(
        app,
        tx,
        plugin,
        command,
        args,
        viewport,
        Some(resize_generation),
    );
}

fn spawn_plugin_command_inner(
    app: &mut App,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    command: String,
    args: String,
    viewport: (u16, u16),
    resize_generation: Option<u64>,
) {
    let Some(client) = app.plugin_by_name(&plugin) else {
        if let Some(expected_generation) = resize_generation {
            app.clear_plugin_view_resize_request(&plugin, &command, expected_generation);
        } else {
            app.push_system_message(format!("plugin `{plugin}` is not available"));
        }
        return;
    };
    let cmd_ctx = app.plugin_command_context(Some(viewport));
    let trusted = app.workspace_trusted();
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = client
            .invoke_command(&command, &args, &cmd_ctx, trusted)
            .await;
        let parsed_view = match &result {
            Ok(output) => {
                output
                    .view
                    .clone()
                    .and_then(|raw| match CachedPluginView::from_value(raw) {
                        Ok(view) => Some(view),
                        Err(err) => {
                            tracing::warn!(
                                plugin = %plugin,
                                command = %command,
                                error = %format_args!("{err:#}"),
                                "ignoring malformed plugin view payload"
                            );
                            None
                        }
                    })
            }
            Err(_) => None,
        };
        _ = tx.send(BackgroundEvent::PluginCommand(Box::new(
            PluginCommandOutcome {
                plugin,
                command,
                args,
                viewport,
                resize_generation,
                parsed_view,
                result,
            },
        )));
    });
}

pub(super) fn apply_plugin_command_outcome<B: Backend, H: RunnerHost<B>>(
    outcome: PluginCommandOutcome,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) -> bool {
    if let Some(expected_generation) = outcome.resize_generation {
        if outcome.result.is_ok()
            && let Some(view) = outcome.parsed_view
        {
            return app.apply_plugin_view_resize(
                &outcome.plugin,
                &outcome.command,
                view,
                outcome.args,
                outcome.viewport,
                expected_generation,
            );
        }
        app.clear_plugin_view_resize_request(
            &outcome.plugin,
            &outcome.command,
            expected_generation,
        );
        return false;
    }

    match outcome.result {
        Ok(output) => {
            if let Some(view) = outcome.parsed_view
                && !view.tabs.is_empty()
            {
                app.open_plugin_view(
                    outcome.plugin,
                    outcome.command,
                    view,
                    outcome.args,
                    outcome.viewport,
                );
                return true;
            }
            match output.mode {
                PluginCommandOutputMode::Markdown => app.push_markdown_message(output.content),

                PluginCommandOutputMode::System => app.push_system_message(output.content),

                PluginCommandOutputMode::Prompt => {
                    if app.is_busy() {
                        app.push_notice(
                            BUSY_COMMAND_NOTICE_KEY,
                            NoticeSeverity::Warn,
                            "Cannot submit plugin prompt while the agent is busy.",
                        );
                    } else if app.is_loading_plugins() {
                        app.queue_pending_submit(output.content, Vec::new());
                    } else {
                        let messages = app.submit_user_message(output.content, Vec::new());
                        start_agent_turn(app, messages, active_turn, host);
                    }
                }
            }
        }

        Err(err) => {
            app.push_system_message(format!(
                "plugin `{}` command `/{}` failed: {err}",
                outcome.plugin, outcome.command
            ));
        }
    }
    false
}

fn handle_reload_plugins<B, H>(ctx: &mut LoopContext<'_, B, H>)
where
    B: Backend,
    H: RunnerHost<B>,
{
    _ = spawn_plugin_load(
        ctx.app,
        ctx.host,
        &ctx.state.background_tx,
        &mut ctx.state.active_plugin_load,
        PluginLoadKind::Reload,
    );
}

pub(super) fn spawn_plugin_load<B, H>(
    app: &mut App,
    host: &H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    active_plugin_load: &mut ActivePluginLoad,
    kind: PluginLoadKind,
) -> bool
where
    B: Backend,
    H: RunnerHost<B>,
{
    if let Some(active) = app.plugin_load_kind() {
        if kind == PluginLoadKind::Reload {
            let msg = match active {
                PluginLoadKind::Startup => "Plugins are still loading.",
                PluginLoadKind::Reload => "Plugin reload is already in progress.",
            };
            app.push_system_message(msg);
        }
        return false;
    }
    if kind == PluginLoadKind::Reload && app.has_active_single_restarts() {
        app.push_system_message("A plugin or service restart is already in progress.");
        return false;
    }

    let reloader = host.plugin_reloader();
    if kind == PluginLoadKind::Startup && reloader.is_none() {
        return false;
    }

    app.begin_plugin_load(kind);
    let tx = tx.clone();
    let handle = if let Some(reloader) = reloader {
        tokio::spawn(async move {
            let prepared = reloader.prepare().await;
            _ = tx.send(BackgroundEvent::PluginLoad(PluginLoadOutcome {
                kind,
                payload: PreparedPluginPayload::Prepared(prepared),
            }));
        })
    } else {
        let current_plugins = app.plugins().to_vec();
        tokio::spawn(async move {
            let outcome = reload_plugins_in_place(current_plugins).await;
            _ = tx.send(BackgroundEvent::PluginLoad(PluginLoadOutcome {
                kind,
                payload: PreparedPluginPayload::InPlace(outcome),
            }));
        })
    };
    active_plugin_load.set(handle);
    true
}

pub(super) fn apply_plugin_load_outcome<B, H>(
    outcome: PluginLoadOutcome,
    app: &mut App,
    active_turn: &mut ActiveTurn,
    host: &mut H,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let pending_submit = app.finish_plugin_load();
    match outcome.payload {
        PreparedPluginPayload::Prepared(Ok(prepared)) => {
            let reload_outcome = host.apply_prepared_plugins(prepared);
            apply_plugin_load_result(app, reload_outcome, outcome.kind);
            host.sync_context_metadata(app);
            reconcile_session_mode_after_plugin_load(app, host, outcome.kind);
        }

        PreparedPluginPayload::Prepared(Err(err)) => {
            let verb = match outcome.kind {
                PluginLoadKind::Startup => "load",
                PluginLoadKind::Reload => "reload",
            };
            app.push_system_message(format!("failed to {verb} plugins: {err:#}"));
        }

        PreparedPluginPayload::InPlace(reload_outcome) => {
            apply_plugin_load_result(app, reload_outcome, outcome.kind);
            host.sync_context_metadata(app);
            reconcile_session_mode_after_plugin_load(app, host, outcome.kind);
        }
    }

    if let Some(pending) = pending_submit
        && !app.is_busy()
    {
        let messages = app.submit_user_message(pending.text, pending.attachments);
        start_agent_turn(app, messages, active_turn, host);
    }
}

pub(super) fn reconcile_session_mode_after_plugin_load<B, H>(
    app: &mut App,
    host: &mut H,
    kind: PluginLoadKind,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    let has_classifier = app.has_permission_classifier();
    if kind == PluginLoadKind::Startup
        && !app.user_selected_session_mode()
        && has_classifier
        && app.session_mode() == SessionMode::Manual
    {
        host.set_session_mode(SessionMode::Auto);
        app.set_session_mode_silent(SessionMode::Auto);
    } else if !has_classifier && app.session_mode() == SessionMode::Auto {
        host.set_session_mode(SessionMode::Manual);
        app.set_session_mode_silent(SessionMode::Manual);
    }
}

#[cfg(test)]
pub(super) fn apply_plugin_reload_outcome(app: &mut App, outcome: PluginReloadOutcome) {
    apply_plugin_load_result(app, outcome, PluginLoadKind::Reload);
}

fn apply_plugin_load_result(app: &mut App, outcome: PluginReloadOutcome, kind: PluginLoadKind) {
    app.replace_plugins(outcome.plugins);
    if let Some(guard_rules) = outcome.guard_rules {
        let mut policy = app.mode_policy().clone();
        policy.guard_rules = guard_rules;
        app.set_mode_policy(policy);
    }

    let reloaded = app.plugins().iter().filter(|p| !p.is_unavailable()).count();
    let failed = outcome.failed;
    for (name, err) in &failed {
        app.mark_plugin_unavailable_with_reason(name.clone(), err);
    }

    match kind {
        PluginLoadKind::Startup => {
            if !failed.is_empty() {
                let details = failed
                    .iter()
                    .map(|(name, err)| format!("{name}: {err}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                let noun = crate::pluralize(failed.len(), "plugin", "plugins");
                app.push_system_message(format!(
                    "Failed to load {} {noun} ({details}). Run `/plugin reload` to retry.",
                    failed.len()
                ));
            }
        }

        PluginLoadKind::Reload => {
            if reloaded == 0 && failed.is_empty() {
                app.push_system_message("No plugins configured to reload.");
            } else if failed.is_empty() {
                let noun = crate::pluralize(reloaded, "plugin", "plugins");
                app.push_system_message(format!("Reloaded {reloaded} {noun}."));
            } else {
                let details = failed
                    .iter()
                    .map(|(name, err)| format!("{name}: {err}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                let noun = crate::pluralize(reloaded, "plugin", "plugins");
                let failed_count = failed.len();
                app.push_system_message(format!(
                    "Reloaded {reloaded} {noun}, {failed_count} failed ({details})."
                ));
            }
        }
    }
}

fn handle_reload_plugin<B, H>(ctx: &mut LoopContext<'_, B, H>, name: String)
where
    B: Backend,
    H: RunnerHost<B>,
{
    spawn_single_plugin_reload(ctx.app, ctx.host, &ctx.state.background_tx, name);
}

pub(super) fn spawn_single_plugin_reload<B, H>(
    app: &mut App,
    host: &H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    target: String,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    if app.is_loading_plugins() {
        app.push_system_message("Plugins are currently loading.");
        return;
    }
    if app.is_reloading_plugin(&target) || app.has_restarting_service_for_plugin(&target) {
        return;
    }

    let reloader = host.plugin_reloader();
    let existing = app.plugin_by_name(&target);
    if reloader.is_none() && existing.is_none() {
        app.push_system_message(format!("Plugin `{target}` is not available to restart."));
        return;
    }

    app.begin_single_plugin_reload(target.clone());
    let tx = tx.clone();
    if let Some(reloader) = reloader {
        tokio::spawn(async move {
            let prepared = reloader.prepare_one(&target).await;
            _ = tx.send(BackgroundEvent::SinglePluginTask(SinglePluginTaskOutcome {
                target,
                payload: SinglePluginPayload::Prepared(prepared),
            }));
        });
    } else if let Some(client) = existing {
        tokio::spawn(async move {
            let result = client
                .reload()
                .await
                .map(|()| client)
                .map_err(|err| err.to_string());
            _ = tx.send(BackgroundEvent::SinglePluginTask(SinglePluginTaskOutcome {
                target,
                payload: SinglePluginPayload::InPlace(result),
            }));
        });
    }
}

pub(super) fn apply_single_plugin_task_outcome<B, H>(
    outcome: SinglePluginTaskOutcome,
    app: &mut App,
    host: &mut H,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    match outcome.payload {
        SinglePluginPayload::Prepared(Ok(prepared)) => {
            match host.apply_prepared_single_plugin(&outcome.target, prepared) {
                SinglePluginReloadOutcome::Single { client, error } => {
                    app.apply_single_plugin_reload(
                        &outcome.target,
                        client,
                        error.as_deref(),
                        false,
                    );
                }
                SinglePluginReloadOutcome::Full(full) => {
                    apply_plugin_load_result(app, full, PluginLoadKind::Reload);
                }
            }
            host.sync_context_metadata(app);
            reconcile_session_mode_after_plugin_load(app, host, PluginLoadKind::Reload);
        }

        SinglePluginPayload::Prepared(Err(err)) => {
            let msg = format!("{err:#}");
            app.apply_single_plugin_reload(&outcome.target, None, Some(&msg), true);
        }

        SinglePluginPayload::InPlace(Ok(client)) => {
            app.apply_single_plugin_reload(&outcome.target, Some(client), None, true);
            host.sync_context_metadata(app);
            reconcile_session_mode_after_plugin_load(app, host, PluginLoadKind::Reload);
        }

        SinglePluginPayload::InPlace(Err(err)) => {
            app.apply_single_plugin_reload(&outcome.target, None, Some(&err), true);
        }
    }
}

fn handle_restart_plugin_service<B, H>(
    ctx: &mut LoopContext<'_, B, H>,
    plugin: String,
    service: String,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    spawn_service_restart(ctx.app, ctx.host, &ctx.state.background_tx, plugin, service);
}

pub(super) fn spawn_service_restart<B, H>(
    app: &mut App,
    host: &H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
    plugin: String,
    service: String,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    if app.is_loading_plugins() {
        app.push_system_message("Plugins are currently loading.");
        return;
    }
    if app.is_reloading_plugin(&plugin) || app.is_restarting_service(&plugin, &service) {
        return;
    }

    let Some(client) = app.plugin_by_name(&plugin) else {
        spawn_single_plugin_reload(app, host, tx, plugin);
        return;
    };
    if !client.negotiated_protocol().capabilities.service_restart {
        spawn_single_plugin_reload(app, host, tx, plugin);
        return;
    }

    let prompt_params = PromptSectionsParams {
        cwd: app.cwd().map(PathBuf::from),
        trusted: app.workspace_trusted(),
    };
    app.begin_service_restart(plugin.clone(), service.clone());
    let tx = tx.clone();
    tokio::spawn(async move {
        let outcome = match client.restart_service(&service).await {
            Ok(_) => {
                let refreshed_sections = if client
                    .negotiated_protocol()
                    .capabilities
                    .dynamic_prompt_sections
                {
                    match client.prompt_sections(&prompt_params).await {
                        Ok(sections) => Some(sections),
                        Err(err) => {
                            tracing::warn!(
                                plugin = %plugin,
                                error = %err,
                                "failed to refresh dynamic plugin prompt sections after service restart"
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                ServiceRestartOutcome::Completed(Ok(refreshed_sections))
            }
            Err(PluginError::Rpc {
                code: RPC_METHOD_NOT_FOUND,
                ..
            }) => ServiceRestartOutcome::FallbackToPluginReload,
            Err(err) => ServiceRestartOutcome::Completed(Err(err.to_string())),
        };
        _ = tx.send(BackgroundEvent::ServiceRestart(ServiceRestartTaskOutcome {
            plugin,
            service,
            outcome,
        }));
    });
}

pub(super) fn apply_service_restart_outcome<B, H>(
    outcome: ServiceRestartTaskOutcome,
    app: &mut App,
    host: &mut H,
    tx: &mpsc::UnboundedSender<BackgroundEvent>,
) where
    B: Backend,
    H: RunnerHost<B>,
{
    match outcome.outcome {
        ServiceRestartOutcome::FallbackToPluginReload => {
            app.finish_service_restart(&outcome.plugin, &outcome.service);
            spawn_single_plugin_reload(app, host, tx, outcome.plugin);
        }

        ServiceRestartOutcome::Completed(Ok(refreshed_sections)) => {
            host.apply_service_restart(&outcome.plugin, refreshed_sections);
            app.refresh_plugin_after_service_restart(&outcome.plugin, &outcome.service);
            host.sync_context_metadata(app);
        }

        ServiceRestartOutcome::Completed(Err(err)) => {
            app.finish_service_restart(&outcome.plugin, &outcome.service);
            app.push_system_message(format!(
                "Failed to restart service `{}` on plugin `{}`: {err}",
                outcome.service, outcome.plugin
            ));
        }
    }
}

fn handle_run_doctor<B, H>(ctx: &mut LoopContext<'_, B, H>, generation: u64)
where
    B: Backend,
    H: RunnerHost<B>,
{
    let Some(runner) = ctx.host.doctor_runner() else {
        ctx.app.apply_doctor_unavailable(generation);
        return;
    };
    let tx = ctx.state.background_tx.clone();
    tokio::spawn(async move {
        let result = runner.run().await;
        _ = tx.send(BackgroundEvent::Doctor(DoctorRunOutcome {
            generation,
            result,
        }));
    });
}

fn handle_switch_model<B, H>(ctx: &mut LoopContext<'_, B, H>, target: &str)
where
    B: Backend,
    H: RunnerHost<B>,
{
    let current_effort = ctx.app.reasoning_effort();
    match ctx.host.switch_model(target, current_effort) {
        Ok(outcome) => {
            let display = outcome.target.display_model().to_owned();
            let resolved_effort = outcome.target.reasoning_effort;
            let persist_value = outcome.active_model_key.clone();
            ctx.app
                .apply_model_switch(&outcome.target, outcome.active_model_key);
            ctx.host.sync_context_metadata(ctx.app);
            let (severity, message) =
                format_model_switch_notice(&display, outcome.requested_effort, resolved_effort);
            ctx.app.notify_session_only_switch(
                MODEL_SWITCH_NOTICE_KEY,
                severity,
                message,
                persist_value.as_deref().map(|key| ("default_model", key)),
                None,
            );
        }
        Err(err) => {
            upsert_model_notice(
                ctx.app,
                MODEL_SWITCH_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Failed to switch model: {err}"),
            );
        }
    }
}

fn format_model_switch_notice(
    model_display: &str,
    requested_effort: Option<ReasoningEffort>,
    resolved_effort: Option<ReasoningEffort>,
) -> (NoticeSeverity, String) {
    match (requested_effort, resolved_effort) {
        (Some(req), Some(actual)) if actual != req => (
            NoticeSeverity::Warn,
            format!("Model: {model_display} (effort clamped {req} -> {actual})"),
        ),
        (Some(req), None) => (
            NoticeSeverity::Warn,
            format!("Model: {model_display} (effort {req} unsupported, cleared)"),
        ),
        (_, Some(actual)) => (
            NoticeSeverity::Info,
            format!("Model: {model_display} (effort: {actual})"),
        ),
        (None, None) => (NoticeSeverity::Info, format!("Model: {model_display}")),
    }
}

fn upsert_model_notice(
    app: &mut App,
    key: &'static str,
    severity: NoticeSeverity,
    message: String,
) {
    app.notices_mut()
        .upsert(Notice::new(key, severity, message).queued_for(MODEL_NOTICE_TTL));
}

pub(super) fn switch_agent_model(
    agent: &mut Agent,
    resolver: Option<&ConfigModelResolver>,
    target: &str,
    current_effort: Option<ReasoningEffort>,
) -> std::result::Result<ModelSwitchOutcome, String> {
    let Some(resolver) = resolver else {
        return Err(MODEL_SWITCHING_UNAVAILABLE_MESSAGE.to_owned());
    };
    let requested_effort = current_effort.or_else(|| resolver.configured_reasoning_effort(target));
    let switched = resolver
        .resolve(None, Some(target), current_effort)
        .map_err(|err| err.to_string())?;
    let active_model_key = resolver
        .models()
        .contains_key(target)
        .then(|| target.to_owned());
    let catalog_model = resolver.catalog_model_for(active_model_key.as_deref(), &switched.model);
    resolver.set_default_target_with_key(switched.clone(), active_model_key.clone());
    agent.apply_model_target(&switched, catalog_model);
    Ok(ModelSwitchOutcome {
        target: switched,
        active_model_key,
        requested_effort,
    })
}

fn handle_set_reasoning_effort<B, H>(ctx: &mut LoopContext<'_, B, H>, requested: ReasoningEffort)
where
    B: Backend,
    H: RunnerHost<B>,
{
    let clamped = ctx
        .host
        .set_reasoning_effort(requested, ctx.app.active_model_key());
    ctx.app.set_reasoning_effort(clamped);
    let display = ctx.app.model_display_name().to_owned();
    let (severity, message) = format_effort_switch_notice(&display, requested, clamped);
    let persist = clamped
        .zip(ctx.app.active_model_key())
        .map(|(level, key)| (format!("models.{key}.reasoning_effort"), level.to_string()));
    ctx.app.notify_session_only_switch(
        EFFORT_SWITCH_NOTICE_KEY,
        severity,
        message,
        persist
            .as_ref()
            .map(|(key, value)| (key.as_str(), value.as_str())),
        None,
    );
}

fn format_effort_switch_notice(
    model_display: &str,
    requested: ReasoningEffort,
    clamped: Option<ReasoningEffort>,
) -> (NoticeSeverity, String) {
    match clamped {
        Some(actual) if actual == requested => (NoticeSeverity::Info, format!("Effort: {actual}")),
        Some(actual) => (
            NoticeSeverity::Warn,
            format!("Effort: {actual} (clamped from {requested} for {model_display})"),
        ),
        None => (
            NoticeSeverity::Warn,
            format!("Effort: unsupported by {model_display} (clamped from {requested})"),
        ),
    }
}

pub(super) fn set_agent_reasoning_effort(
    agent: &mut Agent,
    resolver: Option<&ConfigModelResolver>,
    active_model_key: Option<&str>,
    requested: ReasoningEffort,
) -> Option<ReasoningEffort> {
    let entry = match resolver {
        Some(resolver) => resolver.catalog_model_for(active_model_key, &agent.config().model),
        None => crate::app::builtin_catalog().get(&agent.config().model),
    };
    let clamped = entry.map_or(Some(requested), |model| {
        model.clamp_reasoning_effort(requested)
    });
    agent.set_reasoning_effort(clamped);
    clamped
}

fn handle_interrupt_turn(
    app: &mut App,
    turn_persistence: &mut TurnPersistence,
    active_turn: &mut ActiveTurn,
    active_manual_compact: &mut ActiveBackgroundOp,
) {
    prune_injected_peer_mail(app, active_turn);
    active_turn.cancel_and_clear();
    active_manual_compact.cancel_and_clear();
    app.clear_restarting_plugins();
    reconcile_persisted_history_after_incomplete_turn(app, turn_persistence);
}

fn handle_suspend_action<B, H>(ctx: &mut LoopContext<'_, B, H>) -> Result<()>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
    H: RunnerHost<B>,
{
    ctx.host.on_suspend(ctx.terminal)?;
    let size = ctx.terminal.size()?;
    ctx.state.terminal_size = (size.width, size.height);
    Ok(())
}

fn handle_quit_action<B: Backend, H: RunnerHost<B>>(
    ctx: &mut LoopContext<'_, B, H>,
) -> LoopControl {
    ctx.cancel_all_active();
    LoopControl::Break
}
