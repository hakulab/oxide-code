//! Slash, doctor, plugin, and compaction command execution for [`SessionWorker`].

use std::sync::Arc;

use ox_core::agent::{CancellationToken, PreparedCompaction};
use ox_core::commands::{CommandExecution, HeadlessCommandAction, parse_headless_command};
use ox_core::compaction::{CompactionError, CompactionTrigger, format_nothing_to_compact};
use ox_core::context::{
    SessionContextSnapshot, build_session_context_snapshot, format_context_breakdown_markdown,
};
use ox_core::doctor::{
    DOCTOR_UNAVAILABLE_MESSAGE, format_doctor_failed, format_doctor_report_markdown,
};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginClient, PluginCommandOutputMode, PromptSectionsParams};
use ox_core::prompt::PromptSection;
use ox_core::skills::format_skill_prompt;
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::wire::{PermissionSendStatus, UpdateSink, publish_text_chunk, send_result_with_writer};
use super::{
    QueuedPrompt, QueuedWork, SessionCommand, SessionWorker, WorkerControl, recv_team_event,
};
use crate::commands::{
    build_plugin_command_context, build_session_commands, format_effort_status, format_mode_status,
    format_model_status, leading_prompt_text, replace_leading_text,
    resolve_session_model_display_name, resolve_session_provider,
};
use crate::config::{
    CONFIG_ID_MODEL, CONFIG_ID_THOUGHT_LEVEL, THOUGHT_LEVEL_DEFAULT, apply_config_option,
    apply_session_mode, build_config_options,
};
use crate::event_bus::{ClientId, SessionEventBus};
use crate::writer::{OutboundWriter, WriteStatus};

impl SessionWorker {
    pub(super) async fn handle_prompt_submission_idle(&mut self, queued: QueuedPrompt) -> bool {
        let Some(action) = self.parse_or_queue_prompt(queued).await else {
            return self.is_worker_closed();
        };

        match action {
            ParsedPromptAction::Immediate {
                client_id,
                id,
                reply_to,
                action,
            } => match action {
                HeadlessCommandAction::Doctor => {
                    self.execute_doctor_command_idle(client_id, id, reply_to)
                        .await
                }
                immediate => {
                    self.execute_immediate_command(id, &reply_to, immediate)
                        .await
                        == WriteStatus::Closed
                }
            },

            ParsedPromptAction::Plugin {
                queued,
                plugin_name,
                command_name,
                args,
            } => {
                self.execute_plugin_command_idle(queued, &plugin_name, &command_name, &args)
                    .await
            }
        }
    }

    pub(super) async fn handle_prompt_submission_in_flight(
        &mut self,
        queued: QueuedPrompt,
    ) -> WriteStatus {
        let Some(action) = self.parse_or_queue_prompt(queued).await else {
            return self.write_status();
        };

        match action {
            ParsedPromptAction::Immediate {
                client_id,
                id,
                reply_to,
                action,
            } => match action {
                HeadlessCommandAction::Doctor => {
                    self.spawn_doctor_command_in_flight(client_id, id, reply_to)
                        .await
                }
                immediate => {
                    self.execute_immediate_command(id, &reply_to, immediate)
                        .await
                }
            },

            ParsedPromptAction::Plugin {
                queued,
                plugin_name,
                command_name,
                args,
            } => {
                self.spawn_plugin_command_in_flight(queued, plugin_name, command_name, args)
                    .await
            }
        }
    }

    async fn parse_or_queue_prompt(
        &mut self,
        mut queued: QueuedPrompt,
    ) -> Option<ParsedPromptAction> {
        let parsed = leading_prompt_text(&queued.user_message)
            .and_then(|text| parse_headless_command(&self.command_catalog, text));
        let Some(parsed) = parsed else {
            self.prompt_queue.push_back(QueuedWork::Prompt(queued));
            return None;
        };

        let action = match parsed {
            Ok(action) => action,
            Err(err) => {
                _ = self
                    .finish_command_reply(&queued.reply_to, queued.id, &err)
                    .await;
                return None;
            }
        };

        match action.execution() {
            CommandExecution::Immediate => match action {
                HeadlessCommandAction::Plugin {
                    plugin_name,
                    command_name,
                    args,
                } => Some(ParsedPromptAction::Plugin {
                    queued,
                    plugin_name,
                    command_name,
                    args,
                }),

                immediate => Some(ParsedPromptAction::Immediate {
                    client_id: queued.client_id,
                    id: queued.id,
                    reply_to: queued.reply_to,
                    action: immediate,
                }),
            },

            CommandExecution::Queued => match action {
                HeadlessCommandAction::Compact { focus } => {
                    self.prompt_queue.push_back(QueuedWork::Compact {
                        client_id: queued.client_id,
                        id: queued.id,
                        reply_to: queued.reply_to,
                        focus,
                    });
                    None
                }

                HeadlessCommandAction::Skill { name, args } => {
                    match self.session.agent().skills().load_body(&name) {
                        Ok(body) => {
                            replace_leading_text(
                                &mut queued.user_message,
                                format_skill_prompt(&name, &body, &args),
                            );
                            if !queued.user_message.loaded_skills.contains(&name) {
                                queued.user_message.loaded_skills.push(name);
                            }
                            self.prompt_queue.push_back(QueuedWork::Prompt(queued));
                        }
                        Err(err) => {
                            let msg = format!("Failed to load skill `{name}`: {err}");
                            _ = self
                                .finish_command_reply(&queued.reply_to, queued.id, &msg)
                                .await;
                        }
                    }
                    None
                }

                _ => unreachable!("only Compact and Skill are queued actions"),
            },
        }
    }

    pub(super) async fn execute_doctor_command_idle(
        &mut self,
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
    ) -> bool {
        let Some(runner) = self.session.doctor_runner().cloned() else {
            return self
                .finish_command_reply(&reply_to, id, DOCTOR_UNAVAILABLE_MESSAGE)
                .await
                == WriteStatus::Closed;
        };
        let result = match self
            .await_idle_command_future(client_id, id.as_ref(), &reply_to, None, runner.run())
            .await
        {
            IdleFutureOutcome::Completed(result) => result,
            IdleFutureOutcome::Interrupted { should_exit } => return should_exit,
        };
        let reply = match result {
            Ok(report) => format_doctor_report_markdown(&report),
            Err(err) => format_doctor_failed(err),
        };
        self.finish_command_reply(&reply_to, id, &reply).await == WriteStatus::Closed
    }

    pub(super) async fn spawn_doctor_command_in_flight(
        &mut self,
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
    ) -> WriteStatus {
        let Some(runner) = self.session.doctor_runner().cloned() else {
            return self
                .finish_command_reply(&reply_to, id, DOCTOR_UNAVAILABLE_MESSAGE)
                .await;
        };
        let event_bus = Arc::clone(&self.event_bus);
        let session_id = self.session_id.clone();
        let task_cancel = self.session_cancel.child_token();
        let guard = self
            .in_flight_commands
            .register(client_id, id.clone(), task_cancel.clone());
        tokio::spawn(async move {
            let _guard = guard;
            tokio::select! {
                biased;

                () = task_cancel.cancelled() => {
                    if let Some(id) = id {
                        _ = send_cancelled_result_with_writer(&reply_to, &session_id, id).await;
                    }
                }

                result = runner.run() => {
                    let reply = match result {
                        Ok(report) => format_doctor_report_markdown(&report),
                        Err(err) => format_doctor_failed(err),
                    };
                    _ = finish_command_reply_with_bus(&event_bus, &reply_to, &session_id, id, &reply).await;
                }
            }
        });
        self.write_status()
    }

    async fn await_idle_command_future<T, F>(
        &mut self,
        client_id: ClientId,
        request_id: Option<&Value>,
        reply_to: &OutboundWriter,
        cancel: Option<&CancellationToken>,
        future: F,
    ) -> IdleFutureOutcome<T>
    where
        F: std::future::Future<Output = T>,
    {
        let session_end_count_before = self.session.agent().session_end_hook_count();
        let output_closed = self.output_closed.clone();
        tokio::pin!(future);

        let control = loop {
            tokio::select! {
                biased;

                () = async {
                    if let Some(token) = &output_closed {
                        token.cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    break WorkerControl::OutputClosed;
                }

                output = &mut future => {
                    return IdleFutureOutcome::Completed(output);
                }

                Some(pending) = self.permission_rx.recv() => {
                    match self.send_permission_request(pending, true).await {
                        PermissionSendStatus::Closed => break WorkerControl::OutputClosed,
                        PermissionSendStatus::Written(_) => {}
                    }
                }

                event = recv_team_event(&mut self.team_event_rx) => {
                    match event {
                        Some(event) => {
                            if self.write_team_event(&event).await == WriteStatus::Closed {
                                break WorkerControl::OutputClosed;
                            }
                        }
                        None => {
                            self.team_event_rx = None;
                        }
                    }
                }

                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break WorkerControl::Shutdown;
                    };
                    if let Some(ctrl) = self
                        .handle_in_flight_command(cmd, request_id.map(|id| (client_id, id)), None)
                        .await
                    {
                        break ctrl;
                    }
                }
            }
        };

        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        if matches!(control, WorkerControl::OutputClosed) {
            self.session_cancel.cancel();
            return IdleFutureOutcome::Interrupted { should_exit: true };
        }
        if let Some(id) = request_id.cloned()
            && self
                .send_result_to(reply_to, id, json!({ "stopReason": "cancelled" }))
                .await
                == WriteStatus::Closed
        {
            return IdleFutureOutcome::Interrupted { should_exit: true };
        }
        let should_exit = self
            .finish_worker_control(session_end_count_before, control)
            .await;
        IdleFutureOutcome::Interrupted { should_exit }
    }

    async fn execute_immediate_command(
        &mut self,
        id: Option<Value>,
        reply_to: &OutboundWriter,
        action: HeadlessCommandAction,
    ) -> WriteStatus {
        match action {
            HeadlessCommandAction::Context => {
                let snapshot = self.session_context_snapshot();
                let markdown = format_context_breakdown_markdown(&snapshot);
                self.finish_command_reply(reply_to, id, &markdown).await
            }

            HeadlessCommandAction::Mode(None) => {
                let reply = format_mode_status(&self.session);
                self.finish_command_reply(reply_to, id, &reply).await
            }

            HeadlessCommandAction::Mode(Some(mode)) => {
                let outcome = match apply_session_mode(self.session.agent_mut(), mode.as_str()) {
                    Ok(outcome) => outcome,
                    Err(err) => return self.finish_command_reply(reply_to, id, &err.message).await,
                };
                self.sync_runtime_meta();
                if outcome.changed
                    && self.write_mode_and_config_updates(outcome.mode).await == WriteStatus::Closed
                {
                    return WriteStatus::Closed;
                }
                let mode_str = outcome.mode.as_str();
                let reply = format!("Session mode set to `{mode_str}`.");
                self.finish_command_reply(reply_to, id, &reply).await
            }

            HeadlessCommandAction::Model(None) => {
                let reply = format_model_status(&self.session);
                self.finish_command_reply(reply_to, id, &reply).await
            }

            HeadlessCommandAction::Model(Some(target)) => {
                let outcome = match apply_config_option(&mut self.session, CONFIG_ID_MODEL, &target)
                {
                    Ok(outcome) => outcome,
                    Err(err) => return self.finish_command_reply(reply_to, id, &err.message).await,
                };
                self.sync_runtime_meta();
                if outcome.changed {
                    let config_options = build_config_options(&self.session);
                    if self.write_config_option_update(&config_options).await == WriteStatus::Closed
                    {
                        return WriteStatus::Closed;
                    }
                }
                let active = self
                    .session
                    .active_model_key()
                    .unwrap_or_else(|| self.session.agent().config().model.as_str());
                let reply = format!("Active model set to `{active}`.");
                self.finish_command_reply(reply_to, id, &reply).await
            }

            HeadlessCommandAction::Effort(None) => {
                let reply = format_effort_status(&self.session);
                self.finish_command_reply(reply_to, id, &reply).await
            }

            HeadlessCommandAction::Effort(Some(level)) => {
                let outcome =
                    match apply_config_option(&mut self.session, CONFIG_ID_THOUGHT_LEVEL, &level) {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            return self.finish_command_reply(reply_to, id, &err.message).await;
                        }
                    };
                self.sync_runtime_meta();
                if outcome.changed {
                    let config_options = build_config_options(&self.session);
                    if self.write_config_option_update(&config_options).await == WriteStatus::Closed
                    {
                        return WriteStatus::Closed;
                    }
                }
                let current = self.session.agent().config().reasoning_effort.map_or_else(
                    || THOUGHT_LEVEL_DEFAULT.to_owned(),
                    |effort| effort.to_string(),
                );
                let reply = format!("Reasoning effort set to `{current}`.");
                self.finish_command_reply(reply_to, id, &reply).await
            }

            HeadlessCommandAction::Compact { .. }
            | HeadlessCommandAction::Doctor
            | HeadlessCommandAction::Skill { .. }
            | HeadlessCommandAction::Plugin { .. } => {
                unreachable!(
                    "non-immediate or async actions are routed before execute_immediate_command"
                )
            }
        }
    }

    async fn execute_plugin_command_idle(
        &mut self,
        mut queued: QueuedPrompt,
        plugin_name: &str,
        command_name: &str,
        args: &str,
    ) -> bool {
        let Some(client) = self
            .session
            .agent()
            .plugins()
            .and_then(|plugins| plugins.get(plugin_name))
            .cloned()
        else {
            let msg = format!("Plugin `{plugin_name}` is not available.");
            return self
                .finish_command_reply(&queued.reply_to, queued.id, &msg)
                .await
                == WriteStatus::Closed;
        };

        let snapshot = self.session_context_snapshot();
        let ctx = build_plugin_command_context(&self.session, &self.session_id, snapshot);
        let trusted = self.session.agent().trusted();
        let result = match self
            .await_idle_command_future(
                queued.client_id,
                queued.id.as_ref(),
                &queued.reply_to,
                None,
                client.invoke_command(command_name, args, &ctx, trusted),
            )
            .await
        {
            IdleFutureOutcome::Completed(result) => result,
            IdleFutureOutcome::Interrupted { should_exit } => return should_exit,
        };
        match result {
            Ok(output) => {
                if output.manifest.is_some() {
                    let prompt_params = PromptSectionsParams {
                        cwd: Some(self.session.agent().workdir().to_path_buf()),
                        trusted,
                    };
                    let refreshed_sections =
                        fetch_refreshed_prompt_sections(&client, plugin_name, &prompt_params).await;
                    if self
                        .apply_plugin_manifest_refresh(plugin_name, refreshed_sections)
                        .await
                        == WriteStatus::Closed
                    {
                        return true;
                    }
                }
                match output.mode {
                    PluginCommandOutputMode::Markdown | PluginCommandOutputMode::System => {
                        self.finish_command_reply(&queued.reply_to, queued.id, &output.content)
                            .await
                            == WriteStatus::Closed
                    }

                    PluginCommandOutputMode::Prompt => {
                        replace_leading_text(&mut queued.user_message, output.content);
                        self.prompt_queue.push_back(QueuedWork::Prompt(queued));
                        self.is_worker_closed()
                    }
                }
            }

            Err(err) => {
                let msg = format!("Plugin command `/{plugin_name}:{command_name}` failed: {err}");
                self.finish_command_reply(&queued.reply_to, queued.id, &msg)
                    .await
                    == WriteStatus::Closed
            }
        }
    }

    pub(super) async fn spawn_plugin_command_in_flight(
        &mut self,
        queued: QueuedPrompt,
        plugin_name: String,
        command_name: String,
        args: String,
    ) -> WriteStatus {
        let Some(client) = self
            .session
            .agent()
            .plugins()
            .and_then(|plugins| plugins.get(&plugin_name))
            .cloned()
        else {
            let msg = format!("Plugin `{plugin_name}` is not available.");
            return self
                .finish_command_reply(&queued.reply_to, queued.id, &msg)
                .await;
        };

        let snapshot = self.session_context_snapshot();
        let ctx = build_plugin_command_context(&self.session, &self.session_id, snapshot);
        let trusted = self.session.agent().trusted();
        let prompt_params = PromptSectionsParams {
            cwd: Some(self.session.agent().workdir().to_path_buf()),
            trusted,
        };
        let event_bus = Arc::clone(&self.event_bus);
        let session_id = self.session_id.clone();
        let cmd_tx = self.cmd_tx.clone();
        let task_cancel = self.session_cancel.child_token();
        let guard = self.in_flight_commands.register(
            queued.client_id,
            queued.id.clone(),
            task_cancel.clone(),
        );
        tokio::spawn(async move {
            let _guard = guard;
            let result = tokio::select! {
                biased;

                () = task_cancel.cancelled() => {
                    if let Some(id) = queued.id {
                        _ = send_cancelled_result_with_writer(&queued.reply_to, &session_id, id).await;
                    }
                    return;
                }

                result = client.invoke_command(&command_name, &args, &ctx, trusted) => result,
            };
            match result {
                Ok(output) => {
                    if output.manifest.is_some() {
                        let refreshed_prompt_sections =
                            fetch_refreshed_prompt_sections(&client, &plugin_name, &prompt_params)
                                .await;
                        if let Some(tx) = cmd_tx.upgrade() {
                            _ = tx.send(SessionCommand::RefreshPluginManifest {
                                plugin_name: plugin_name.clone(),
                                refreshed_prompt_sections,
                            });
                        }
                    }
                    match output.mode {
                        PluginCommandOutputMode::Markdown | PluginCommandOutputMode::System => {
                            _ = finish_command_reply_with_bus(
                                &event_bus,
                                &queued.reply_to,
                                &session_id,
                                queued.id,
                                &output.content,
                            )
                            .await;
                        }

                        PluginCommandOutputMode::Prompt => {
                            enqueue_plugin_prompt_result(
                                queued,
                                output.content,
                                &session_id,
                                &cmd_tx,
                                &task_cancel,
                            )
                            .await;
                        }
                    }
                }

                Err(err) => {
                    let msg =
                        format!("Plugin command `/{plugin_name}:{command_name}` failed: {err}");
                    _ = finish_command_reply_with_bus(
                        &event_bus,
                        &queued.reply_to,
                        &session_id,
                        queued.id,
                        &msg,
                    )
                    .await;
                }
            }
        });
        self.write_status()
    }
}

async fn enqueue_plugin_prompt_result(
    mut queued: QueuedPrompt,
    content: String,
    session_id: &str,
    cmd_tx: &mpsc::WeakUnboundedSender<SessionCommand>,
    task_cancel: &CancellationToken,
) {
    if task_cancel.is_cancelled() {
        if let Some(id) = queued.id {
            _ = send_cancelled_result_with_writer(&queued.reply_to, session_id, id).await;
        }
        return;
    }
    replace_leading_text(&mut queued.user_message, content);
    let reply_to = queued.reply_to.clone();
    let unsent = match cmd_tx.upgrade() {
        Some(tx) => match tx.send(SessionCommand::EnqueuePrompt {
            queued,
            cancel: task_cancel.clone(),
        }) {
            Ok(()) => None,
            Err(mpsc::error::SendError(SessionCommand::EnqueuePrompt { queued, .. })) => {
                Some(queued.id)
            }
            Err(_) => unreachable!("only EnqueuePrompt is sent here"),
        },
        None => Some(queued.id),
    };
    if let Some(Some(id)) = unsent {
        _ = send_cancelled_result_with_writer(&reply_to, session_id, id).await;
    }
}

impl SessionWorker {
    pub(super) async fn run_compact(
        &mut self,
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
        focus: Option<String>,
    ) -> bool {
        let cancel = CancellationToken::new();
        let compact_fut = self.session.agent().compact_detached(
            self.messages.clone(),
            CompactionTrigger::Manual,
            focus,
            cancel.clone(),
        );
        match self
            .await_idle_command_future(
                client_id,
                id.as_ref(),
                &reply_to,
                Some(&cancel),
                compact_fut,
            )
            .await
        {
            IdleFutureOutcome::Completed(outcome) => {
                self.finish_compact(id, &reply_to, outcome).await
            }
            IdleFutureOutcome::Interrupted { should_exit } => should_exit,
        }
    }

    pub(super) async fn finish_compact(
        &mut self,
        id: Option<Value>,
        reply_to: &OutboundWriter,
        outcome: Option<Result<PreparedCompaction, CompactionError>>,
    ) -> bool {
        let Some(prepared) = outcome else {
            return match id {
                Some(id) => {
                    self.send_result_to(reply_to, id, json!({ "stopReason": "cancelled" }))
                        .await
                        == WriteStatus::Closed
                }
                None => self.is_worker_closed(),
            };
        };

        let result = prepared.and_then(|prepared| {
            self.session
                .agent_mut()
                .commit_compaction(prepared, &mut self.messages)
        });
        match result {
            Ok(outcome) => {
                self.event_bus.set_committed_messages(self.messages.clone());
                self.latest_context_tokens = 0;
                let summary_chars = outcome.summary.chars().count();
                let before = outcome.before_messages;
                let after = outcome.after_messages;
                if self
                    .write_compacted(before, after, summary_chars, CompactionTrigger::Manual)
                    .await
                    == WriteStatus::Closed
                {
                    return true;
                }
                let msg = format!(
                    "Compacted conversation: {before} -> {after} messages ({summary_chars} chars summary)."
                );
                self.finish_command_reply(reply_to, id, &msg).await == WriteStatus::Closed
            }

            Err(CompactionError::NothingToCompact) => {
                let keep_recent_tokens =
                    self.session.agent().config().compaction.keep_recent_tokens;
                let msg = format_nothing_to_compact(keep_recent_tokens);
                self.finish_command_reply(reply_to, id, &msg).await == WriteStatus::Closed
            }

            Err(err) => {
                let msg = format!("Compaction failed: {err}");
                self.finish_command_reply(reply_to, id, &msg).await == WriteStatus::Closed
            }
        }
    }

    pub(super) async fn apply_plugin_manifest_refresh(
        &mut self,
        plugin_name: &str,
        refreshed_prompt_sections: Option<Vec<PromptSection>>,
    ) -> WriteStatus {
        let has_plugin = self
            .session
            .agent()
            .plugins()
            .is_some_and(|plugins| plugins.get(plugin_name).is_some());
        if !has_plugin {
            return self.write_status();
        }
        self.session
            .notify_plugin_manifest_refresh(plugin_name, refreshed_prompt_sections);
        if self.sync_classifier_and_broadcast_mode_updates().await == WriteStatus::Closed {
            return WriteStatus::Closed;
        }
        self.refresh_commands().await
    }

    pub(super) async fn handle_plugin_unavailable(
        &mut self,
        plugin_name: &str,
        reason: &str,
    ) -> WriteStatus {
        let is_attached_unavailable = self
            .session
            .agent()
            .plugins()
            .and_then(|plugins| plugins.get(plugin_name))
            .is_some_and(|client| client.is_unavailable());
        if !is_attached_unavailable {
            return self.write_status();
        }

        let was_auto = self.session.agent().session_mode() == SessionMode::Auto;
        if self.sync_classifier_and_broadcast_mode_updates().await == WriteStatus::Closed {
            return WriteStatus::Closed;
        }
        let downgraded = was_auto && self.session.agent().session_mode() == SessionMode::Manual;
        let reason = reason.lines().next().unwrap_or("").trim();
        let mut parts = Vec::with_capacity(2);
        if reason.is_empty() {
            parts.push(format!("Plugin `{plugin_name}` is unavailable."));
        } else {
            parts.push(format!("Plugin `{plugin_name}` is unavailable ({reason})."));
        }
        if downgraded {
            parts.push("Session mode downgraded from auto to manual.".to_owned());
        }
        let message = parts.join(" ");
        self.write_warning_notice(&message, &message).await
    }

    async fn sync_classifier_and_broadcast_mode_updates(&mut self) -> WriteStatus {
        let has_classifier = self.session.agent().hooks().has_permission_classifier();
        if !has_classifier && self.session.agent().session_mode() == SessionMode::Auto {
            self.session
                .agent_mut()
                .set_session_mode(SessionMode::Manual);
        }

        let (prev_mode, prev_modes_json, prev_config_options_json) = {
            let meta = lock_unpoisoned(&self.runtime_meta);
            (
                meta.mode,
                meta.modes_json.clone(),
                meta.config_options_json.clone(),
            )
        };
        self.sync_runtime_meta();
        let (new_mode, modes_changed, config_changed) = {
            let meta = lock_unpoisoned(&self.runtime_meta);
            (
                meta.mode,
                meta.modes_json != prev_modes_json,
                meta.config_options_json != prev_config_options_json,
            )
        };

        if new_mode != prev_mode
            && self.write_current_mode_update(new_mode).await == WriteStatus::Closed
        {
            return WriteStatus::Closed;
        }
        if config_changed || modes_changed {
            let config_options = build_config_options(&self.session);
            if self.write_config_option_update(&config_options).await == WriteStatus::Closed {
                return WriteStatus::Closed;
            }
        }
        self.write_status()
    }

    pub(super) async fn refresh_commands(&mut self) -> WriteStatus {
        let (catalog, available_commands) = build_session_commands(&self.session).await;
        self.command_catalog = catalog;
        self.send_session_update(json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": available_commands,
        }))
        .await
    }

    fn session_context_snapshot(&self) -> SessionContextSnapshot {
        let mut snapshot = build_session_context_snapshot(
            self.session.agent(),
            &self.messages,
            self.cumulative_usage,
            self.latest_context_tokens,
            resolve_session_provider(&self.session),
            Some(self.session_id.clone()),
        );
        snapshot.model_display_name = resolve_session_model_display_name(&self.session);
        snapshot
    }

    async fn finish_command_reply(
        &mut self,
        reply_to: &OutboundWriter,
        id: Option<Value>,
        text: &str,
    ) -> WriteStatus {
        let status =
            finish_command_reply_with_bus(&self.event_bus, reply_to, &self.session_id, id, text)
                .await;
        if status == WriteStatus::Closed && self.is_worker_closed() {
            WriteStatus::Closed
        } else {
            WriteStatus::Written
        }
    }
}

async fn fetch_refreshed_prompt_sections(
    client: &PluginClient,
    plugin: &str,
    prompt_params: &PromptSectionsParams,
) -> Option<Vec<PromptSection>> {
    if !client
        .negotiated_protocol()
        .capabilities
        .dynamic_prompt_sections
    {
        return None;
    }
    match client.prompt_sections(prompt_params).await {
        Ok(sections) => Some(sections),
        Err(err) => {
            tracing::warn!(
                plugin = %plugin,
                error = %err,
                "failed to refresh dynamic plugin prompt sections"
            );
            None
        }
    }
}

enum ParsedPromptAction {
    Immediate {
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
        action: HeadlessCommandAction,
    },
    Plugin {
        queued: QueuedPrompt,
        plugin_name: String,
        command_name: String,
        args: String,
    },
}

enum IdleFutureOutcome<T> {
    Completed(T),
    Interrupted { should_exit: bool },
}

async fn send_cancelled_result_with_writer(
    writer: &OutboundWriter,
    session_id: &str,
    id: Value,
) -> WriteStatus {
    send_result_with_writer(writer, session_id, id, json!({ "stopReason": "cancelled" })).await
}

async fn finish_command_reply_with_bus(
    event_bus: &SessionEventBus,
    reply_to: &OutboundWriter,
    session_id: &str,
    id: Option<Value>,
    text: &str,
) -> WriteStatus {
    if !text.is_empty()
        && publish_text_chunk(
            UpdateSink::Bus(event_bus),
            session_id,
            "agent_message_chunk",
            text,
        )
        .await
            == WriteStatus::Closed
    {
        return WriteStatus::Closed;
    }
    match id {
        Some(id) => {
            send_result_with_writer(
                reply_to,
                session_id,
                id,
                json!({ "stopReason": "end_turn" }),
            )
            .await
        }
        None => {
            if reply_to.is_closed() {
                WriteStatus::Closed
            } else {
                WriteStatus::Written
            }
        }
    }
}
