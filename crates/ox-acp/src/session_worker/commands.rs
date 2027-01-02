//! Slash, doctor, plugin, and compaction command execution for [`SessionWorker`].

use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use ox_core::agent::{
    AgentEvent, AgentEventStream, CancellationToken, PreparedCompaction, RunOptions,
};
use ox_core::client::Usage;
use ox_core::commands::{CommandExecution, HeadlessCommandAction, parse_headless_command};
use ox_core::compaction::{CompactionError, CompactionTrigger, format_nothing_to_compact};
use ox_core::context::{
    SessionContextSnapshot, build_session_context_snapshot, compute_agent_context_metadata,
    format_context_breakdown_markdown,
};
use ox_core::doctor::{
    DOCTOR_UNAVAILABLE_MESSAGE, format_doctor_failed, format_doctor_report_markdown,
};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    PluginClient, PluginCommandContext, PluginCommandOutput, PluginCommandOutputMode,
    PromptSectionsParams,
};
use ox_core::prompt::PromptSection;
use ox_core::session::{
    ConflictPolicy, FileRestoreOutcome, FileRestoreReport, RewindTarget, SessionError,
    SessionStore, is_user_turn, with_session_store,
};
use ox_core::subagent::{AgentSpawner, SpawnSpec};
use ox_jsonrpc::RpcError;
use ox_protocol::session::{
    RestoredFileEntry, SessionBtwResult, SessionCompactResult, SessionInvokePluginCommandResult,
    SessionRewindResult,
};
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::wire::{PermissionSendStatus, UpdateSink, publish_text_chunk, send_result_with_writer};
use super::{
    CompactReplyMode, InvokePluginCommandRequest, QueuedPrompt, QueuedWork, SessionCommand,
    SessionWorker, WorkerControl, map_stop_reason, recv_team_event,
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
use crate::updates::build_prompt_response_usage;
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

    async fn parse_or_queue_prompt(&mut self, queued: QueuedPrompt) -> Option<ParsedPromptAction> {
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
                        mode: CompactReplyMode::Prompt,
                    });
                    None
                }

                _ => unreachable!("only Compact is a queued action"),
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
            .await_idle_command_future(
                client_id,
                id.as_ref(),
                &reply_to,
                None,
                json!({ "stopReason": "cancelled" }),
                runner.run(),
            )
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
        cancelled_result: Value,
        future: F,
    ) -> IdleFutureOutcome<T>
    where
        F: std::future::Future<Output = T>,
    {
        let session_close_count_before = self.session.agent().session_close_hook_count();
        let output_closed = self.output_closed.clone();
        tokio::pin!(future);

        let control = loop {
            tokio::select! {
                biased;

                () = super::cancelled_or_pending(output_closed.as_ref()) => {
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
                        .handle_in_flight_command(
                            cmd,
                            request_id.map(|id| (client_id, id)),
                            None,
                            None,
                        )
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
            && self.send_result_to(reply_to, id, cancelled_result).await == WriteStatus::Closed
        {
            return IdleFutureOutcome::Interrupted { should_exit: true };
        }
        let should_exit = self
            .finish_worker_control(session_close_count_before, control)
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
            | HeadlessCommandAction::Plugin { .. } => {
                unreachable!(
                    "non-immediate or async actions are routed before execute_immediate_command"
                )
            }
        }
    }

    pub(super) async fn execute_plugin_command_idle(
        &mut self,
        mut queued: QueuedPrompt,
        plugin_name: &str,
        command_name: &str,
        args: &str,
    ) -> bool {
        let Some(prepared) = self.prepare_plugin_command(plugin_name, None) else {
            let msg = format!("Plugin `{plugin_name}` is not available.");
            return self
                .finish_command_reply(&queued.reply_to, queued.id, &msg)
                .await
                == WriteStatus::Closed;
        };

        let result = match self
            .await_idle_command_future(
                queued.client_id,
                queued.id.as_ref(),
                &queued.reply_to,
                None,
                json!({ "stopReason": "cancelled" }),
                prepared.client.invoke_command(
                    command_name,
                    args,
                    &prepared.context,
                    prepared.trusted,
                ),
            )
            .await
        {
            IdleFutureOutcome::Completed(result) => result,
            IdleFutureOutcome::Interrupted { should_exit } => return should_exit,
        };
        match result {
            Ok(output) => {
                if output.manifest.is_some() {
                    let prompt_params = prepared.prompt_params();
                    let refreshed_sections = prepared
                        .client
                        .refresh_dynamic_prompt_sections(&prompt_params)
                        .await;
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
                        for tag in output.context_tags {
                            if !queued.user_message.context_tags.contains(&tag) {
                                queued.user_message.context_tags.push(tag);
                            }
                        }
                        self.prompt_queue.push_back(QueuedWork::Prompt(queued));
                        self.is_worker_closed()
                    }

                    PluginCommandOutputMode::Command | PluginCommandOutputMode::Action => {
                        let msg = format_unsupported_interactive_mode_error(
                            Some((plugin_name, command_name)),
                            output.mode,
                        );
                        self.finish_command_reply(&queued.reply_to, queued.id, &msg)
                            .await
                            == WriteStatus::Closed
                    }

                    PluginCommandOutputMode::None => {
                        self.finish_command_reply(&queued.reply_to, queued.id, "")
                            .await
                            == WriteStatus::Closed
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
        let Some(prepared) = self.prepare_plugin_command(&plugin_name, None) else {
            let msg = format!("Plugin `{plugin_name}` is not available.");
            return self
                .finish_command_reply(&queued.reply_to, queued.id, &msg)
                .await;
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
            match run_spawned_plugin_command(
                prepared,
                plugin_name,
                command_name,
                args,
                &cmd_tx,
                &task_cancel,
            )
            .await
            {
                SpawnedPluginOutcome::Cancelled => {
                    if let Some(id) = queued.id {
                        _ = send_cancelled_result_with_writer(&queued.reply_to, &session_id, id)
                            .await;
                    }
                }

                SpawnedPluginOutcome::Ok(output) => match output.mode {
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
                            output.context_tags,
                            &session_id,
                            &cmd_tx,
                            &task_cancel,
                        )
                        .await;
                    }

                    PluginCommandOutputMode::Command | PluginCommandOutputMode::Action => {
                        let msg = format_unsupported_interactive_mode_error(None, output.mode);
                        _ = finish_command_reply_with_bus(
                            &event_bus,
                            &queued.reply_to,
                            &session_id,
                            queued.id,
                            &msg,
                        )
                        .await;
                    }

                    PluginCommandOutputMode::None => {
                        _ = finish_command_reply_with_bus(
                            &event_bus,
                            &queued.reply_to,
                            &session_id,
                            queued.id,
                            "",
                        )
                        .await;
                    }
                },

                SpawnedPluginOutcome::Err(msg) => {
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

    fn prepare_plugin_command(
        &self,
        plugin_name: &str,
        render: Option<Value>,
    ) -> Option<PreparedPluginCommand> {
        let client = self
            .session
            .agent()
            .plugins()
            .and_then(|plugins| plugins.get(plugin_name))
            .cloned()?;
        let snapshot = self.session_context_snapshot();
        let context =
            build_plugin_command_context(&self.session, &self.session_id, snapshot, render);
        let trusted = self.session.agent().trusted();
        Some(PreparedPluginCommand {
            client,
            context,
            trusted,
        })
    }

    pub(super) async fn run_compact(
        &mut self,
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
        focus: Option<String>,
        mode: CompactReplyMode,
    ) -> bool {
        if mode == CompactReplyMode::Rpc && self.write_compacting(1, 1).await == WriteStatus::Closed
        {
            return true;
        }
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
                mode.cancelled_result(),
                compact_fut,
            )
            .await
        {
            IdleFutureOutcome::Completed(outcome) => {
                self.finish_compact(id, &reply_to, outcome, mode).await
            }
            IdleFutureOutcome::Interrupted { should_exit } => should_exit,
        }
    }

    pub(super) async fn finish_compact(
        &mut self,
        id: Option<Value>,
        reply_to: &OutboundWriter,
        outcome: Option<Result<PreparedCompaction, CompactionError>>,
        mode: CompactReplyMode,
    ) -> bool {
        let Some(prepared) = outcome else {
            return self
                .send_optional_result(reply_to, id, mode.cancelled_result())
                .await;
        };

        let result = match prepared {
            Ok(prepared) => {
                self.session
                    .agent_mut()
                    .commit_compaction_async(prepared, &mut self.messages)
                    .await
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(outcome) => {
                self.event_bus.set_committed_messages(self.messages.clone());
                self.latest_context_tokens = 0;
                self.sync_runtime_usage();
                self.session.agent_mut().refresh_system_prompt();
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
                match mode {
                    CompactReplyMode::Prompt => {
                        let msg = format!(
                            "Compacted conversation: {before} -> {after} messages ({summary_chars} chars summary)."
                        );
                        self.finish_command_reply(reply_to, id, &msg).await == WriteStatus::Closed
                    }
                    CompactReplyMode::Rpc => {
                        let payload = serde_json::to_value(SessionCompactResult {
                            compacted: true,
                            before_messages: Some(before),
                            after_messages: Some(after),
                            summary_chars: Some(summary_chars),
                            reason: None,
                        })
                        .expect("serialize compact result");
                        self.send_optional_result(reply_to, id, payload).await
                    }
                }
            }

            Err(CompactionError::NothingToCompact) => match mode {
                CompactReplyMode::Prompt => {
                    let keep_recent_tokens =
                        self.session.agent().config().compaction.keep_recent_tokens;
                    let msg = format_nothing_to_compact(keep_recent_tokens);
                    self.finish_command_reply(reply_to, id, &msg).await == WriteStatus::Closed
                }
                CompactReplyMode::Rpc => {
                    let payload = serde_json::to_value(SessionCompactResult {
                        compacted: false,
                        before_messages: None,
                        after_messages: None,
                        summary_chars: None,
                        reason: Some("nothing_to_compact".to_owned()),
                    })
                    .expect("serialize compact result");
                    self.send_optional_result(reply_to, id, payload).await
                }
            },

            Err(err) => self.handle_compact_error(id, reply_to, &err, mode).await,
        }
    }

    pub(super) async fn send_optional_result(
        &mut self,
        reply_to: &OutboundWriter,
        id: Option<Value>,
        result: Value,
    ) -> bool {
        match id {
            Some(id) => self.send_result_to(reply_to, id, result).await == WriteStatus::Closed,
            None => self.is_worker_closed(),
        }
    }

    async fn handle_compact_error(
        &mut self,
        id: Option<Value>,
        reply_to: &OutboundWriter,
        err: &CompactionError,
        mode: CompactReplyMode,
    ) -> bool {
        if mode == CompactReplyMode::Prompt {
            let msg = format!("Compaction failed: {err}");
            return self.finish_command_reply(reply_to, id, &msg).await == WriteStatus::Closed;
        }
        let err_msg = err.to_string();
        if self.write_compaction_failed(&err_msg, 1).await == WriteStatus::Closed {
            return true;
        }
        self.send_error_to(
            reply_to,
            id,
            crate::internal_error(format!("compaction failed: {err_msg}")),
        )
        .await
            == WriteStatus::Closed
    }

    pub(super) async fn handle_rewind(
        &mut self,
        reply_to: &OutboundWriter,
        id: Option<Value>,
        turn_index: usize,
        restore_files: bool,
        files_only: bool,
        force_overwrite: bool,
    ) -> WriteStatus {
        if files_only && self.session_store.is_none() {
            return self
                .send_error_to(
                    reply_to,
                    id,
                    RpcError::invalid_params(
                        "filesOnly rewind requires a persistent session store",
                    ),
                )
                .await;
        }

        let policy = if force_overwrite {
            ConflictPolicy::OverwriteConflicting
        } else {
            ConflictPolicy::SkipConflicting
        };

        let restore_report = if restore_files {
            match execute_rewind_file_restore(
                self.session_store.as_ref(),
                &self.session_id,
                turn_index,
                policy,
            )
            .await
            {
                Ok(report) => report,
                Err(err) => return self.send_error_to(reply_to, id, err).await,
            }
        } else {
            FileRestoreReport::default()
        };

        if !files_only {
            if let Err(err) = self.rewind_session_history(turn_index).await {
                return self.send_error_to(reply_to, id, err).await;
            }
            self.session.agent_mut().reset_context_fill();
            self.latest_context_tokens = 0;
            self.sync_runtime_usage();
            self.event_bus.set_committed_messages(self.messages.clone());
            self.sync_runtime_meta();
        }

        let restored_entries = encode_file_restore_entries(&restore_report);
        let update = json!({
            "sessionUpdate": "session_rewound",
            "turnIndex": turn_index,
            "messageCount": self.messages.len(),
            "restoredFiles": restored_entries,
            "filesOnly": files_only,
        });
        if self.send_session_update(update).await == WriteStatus::Closed {
            return WriteStatus::Closed;
        }

        match id {
            Some(id) => {
                let messages = self
                    .messages
                    .iter()
                    .filter_map(|msg| serde_json::to_value(msg).ok())
                    .collect();
                let payload = serde_json::to_value(SessionRewindResult {
                    turn_index,
                    message_count: self.messages.len(),
                    messages,
                    restored_files: restored_entries,
                    bash_commands: restore_report.bash_commands,
                })
                .expect("serialize rewind result");
                self.send_result_to(reply_to, id, payload).await
            }
            None => self.write_status(),
        }
    }

    async fn rewind_session_history(&mut self, turn_index: usize) -> Result<(), RpcError> {
        if let Some(store) = &self.session_store {
            let session_id = self.session_id.clone();
            let reloaded = with_session_store(store, move |guard| {
                guard
                    .rewind(&session_id, RewindTarget::BeforeActiveUserTurn(turn_index))
                    .map_err(map_rewind_session_error)?;
                guard
                    .load_hydrated_active_messages(&session_id)
                    .map_err(|err| {
                        crate::internal_error(format!("failed to reload rewound messages: {err}"))
                    })
            })
            .await?;
            self.messages = reloaded;
            return Ok(());
        }

        let user_turn_indices: Vec<usize> = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(idx, msg)| is_user_turn(msg).then_some(idx))
            .collect();
        let Some(&target_msg_idx) = user_turn_indices.get(turn_index) else {
            return Err(RpcError::invalid_params(format!(
                "invalid rewind turn index {turn_index} (available turns: {})",
                user_turn_indices.len()
            )));
        };
        self.messages.truncate(target_msg_idx);
        Ok(())
    }

    pub(super) async fn spawn_btw_task(
        &mut self,
        client_id: ClientId,
        id: Option<Value>,
        reply_to: OutboundWriter,
        prompt: String,
        btw_id: String,
    ) -> WriteStatus {
        let history = self.messages.clone();
        let cwd = self.session.agent().workdir().to_path_buf();
        let spec = SpawnSpec::ephemeral_fork(prompt, cwd, history);
        let task_cancel = self.session_cancel.child_token();
        let stream = match AgentSpawner::from_agent(self.session.agent())
            .spawn_stream(spec, RunOptions::default().with_cancel(task_cancel.clone()))
        {
            Ok(run) => run.stream,
            Err(err) => {
                return self
                    .send_error_to(
                        &reply_to,
                        id,
                        crate::internal_error(format!("ephemeral fork failed: {err}")),
                    )
                    .await;
            }
        };

        let event_bus = Arc::clone(&self.event_bus);
        let session_id = self.session_id.clone();
        let guard = self
            .in_flight_commands
            .register(client_id, id.clone(), task_cancel.clone());
        tokio::spawn(async move {
            let _guard = guard;
            drive_btw_stream(
                stream,
                task_cancel,
                &event_bus,
                &reply_to,
                &session_id,
                id,
                &btw_id,
            )
            .await;
        });
        self.write_status()
    }

    pub(super) async fn handle_context_metadata(
        &mut self,
        reply_to: &OutboundWriter,
        id: Option<Value>,
    ) -> WriteStatus {
        let Some(id) = id else {
            return self.write_status();
        };
        let meta = compute_agent_context_metadata(self.session.agent());
        match serde_json::to_value(meta) {
            Ok(value) => self.send_result_to(reply_to, id, value).await,
            Err(err) => {
                self.send_error_to(
                    reply_to,
                    Some(id),
                    crate::internal_error(format!("failed to serialize context metadata: {err}")),
                )
                .await
            }
        }
    }

    pub(super) async fn spawn_invoke_plugin_command_rpc(
        &mut self,
        req: InvokePluginCommandRequest,
    ) -> WriteStatus {
        let InvokePluginCommandRequest {
            client_id,
            id,
            reply_to,
            plugin,
            command,
            args,
            render,
        } = req;
        let Some(prepared) = self.prepare_plugin_command(&plugin, render) else {
            return self
                .send_error_to(
                    &reply_to,
                    id,
                    RpcError::invalid_params(format!("plugin `{plugin}` is not available")),
                )
                .await;
        };
        let session_id = self.session_id.clone();
        let cmd_tx = self.cmd_tx.clone();
        let task_cancel = self.session_cancel.child_token();
        let guard = self
            .in_flight_commands
            .register(client_id, id.clone(), task_cancel.clone());
        tokio::spawn(async move {
            let _guard = guard;
            match run_spawned_plugin_command(prepared, plugin, command, args, &cmd_tx, &task_cancel)
                .await
            {
                SpawnedPluginOutcome::Cancelled => {
                    if let Some(id) = id {
                        _ = reply_to
                            .send_error(
                                Some(id),
                                RpcError::internal_error("plugin command cancelled"),
                            )
                            .await;
                    }
                }

                SpawnedPluginOutcome::Ok(output) => {
                    if let Some(id) = id {
                        let payload = serde_json::to_value(SessionInvokePluginCommandResult {
                            mode: output.mode,
                            content: output.content,
                            description: output.description,
                            view: output.view,
                            manifest_refreshed: output.manifest.is_some(),
                            context_tags: output.context_tags,
                        })
                        .expect("serialize invoke plugin command result");
                        _ = send_result_with_writer(&reply_to, &session_id, id, payload).await;
                    }
                }

                SpawnedPluginOutcome::Err(msg) => {
                    _ = reply_to.send_error(id, crate::internal_error(msg)).await;
                }
            }
        });
        self.write_status()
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
        let (catalog, update) = build_session_commands(&self.session).await;
        self.command_catalog = catalog;
        lock_unpoisoned(&self.runtime_meta).available_commands_update = update.clone();
        self.send_session_update(update).await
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

struct PreparedPluginCommand {
    client: Arc<PluginClient>,
    context: PluginCommandContext,
    trusted: Option<bool>,
}

impl PreparedPluginCommand {
    fn prompt_params(&self) -> PromptSectionsParams {
        PromptSectionsParams {
            cwd: self.context.cwd.clone(),
            trusted: self.trusted,
            pinned_context: Vec::new(),
        }
    }
}

enum SpawnedPluginOutcome {
    Cancelled,
    Ok(Box<PluginCommandOutput>),
    Err(String),
}

async fn run_spawned_plugin_command(
    prepared: PreparedPluginCommand,
    plugin: String,
    command: String,
    args: String,
    cmd_tx: &mpsc::WeakUnboundedSender<SessionCommand>,
    task_cancel: &CancellationToken,
) -> SpawnedPluginOutcome {
    let result = tokio::select! {
        biased;

        () = task_cancel.cancelled() => return SpawnedPluginOutcome::Cancelled,

        result = prepared.client.invoke_command(
            &command,
            &args,
            &prepared.context,
            prepared.trusted,
        ) => result,
    };
    match result {
        Ok(output) => {
            if output.manifest.is_some() {
                let prompt_params = prepared.prompt_params();
                let refreshed_prompt_sections = prepared
                    .client
                    .refresh_dynamic_prompt_sections(&prompt_params)
                    .await;
                if let Some(tx) = cmd_tx.upgrade() {
                    _ = tx.send(SessionCommand::RefreshPluginManifest {
                        plugin_name: plugin,
                        refreshed_prompt_sections,
                    });
                }
            }
            SpawnedPluginOutcome::Ok(Box::new(output))
        }

        Err(err) => SpawnedPluginOutcome::Err(format!(
            "Plugin command `/{plugin}:{command}` failed: {err}"
        )),
    }
}

async fn enqueue_plugin_prompt_result(
    mut queued: QueuedPrompt,
    content: String,
    context_tags: Vec<String>,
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
    for tag in context_tags {
        if !queued.user_message.context_tags.contains(&tag) {
            queued.user_message.context_tags.push(tag);
        }
    }
    let reply_to = queued.reply_to.clone();
    let unsent = match cmd_tx.upgrade() {
        Some(tx) => match tx.send(SessionCommand::EnqueuePrompt {
            queued,
            cancel: task_cancel.clone(),
            steer_if_busy: false,
            wake_if_idle: true,
            delivery_tx: None,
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

async fn send_cancelled_result_with_writer(
    writer: &OutboundWriter,
    session_id: &str,
    id: Value,
) -> WriteStatus {
    send_result_with_writer(writer, session_id, id, json!({ "stopReason": "cancelled" })).await
}

fn format_unsupported_interactive_mode_error(
    target: Option<(&str, &str)>,
    mode: PluginCommandOutputMode,
) -> String {
    let wire_mode = match mode {
        PluginCommandOutputMode::Command => "command",
        PluginCommandOutputMode::Action => "action",
        PluginCommandOutputMode::Markdown => "markdown",
        PluginCommandOutputMode::System => "system",
        PluginCommandOutputMode::Prompt => "prompt",
        PluginCommandOutputMode::None => "none",
    };
    match target {
        Some((plugin, command)) => format!(
            "Plugin command `/{plugin}:{command}` returned interactive output mode `{wire_mode}`, which is not supported in headless ACP sessions."
        ),
        None => format!(
            "Plugin command returned interactive output mode `{wire_mode}`, which is not supported in headless ACP sessions."
        ),
    }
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

async fn execute_rewind_file_restore(
    session_store: Option<&Arc<Mutex<SessionStore>>>,
    session_id: &str,
    turn_index: usize,
    policy: ConflictPolicy,
) -> Result<FileRestoreReport, RpcError> {
    let Some(store) = session_store else {
        return Ok(FileRestoreReport::default());
    };
    let session_id = session_id.to_owned();
    with_session_store(store, move |guard| {
        let plan = guard
            .plan_file_restore(&session_id, RewindTarget::BeforeActiveUserTurn(turn_index))
            .map_err(map_rewind_session_error)?;
        guard
            .execute_file_restore(&plan, policy)
            .map_err(|err| crate::internal_error(format!("failed to restore files: {err}")))
    })
    .await
}

fn map_rewind_session_error(err: SessionError) -> RpcError {
    match err {
        SessionError::NotFound { .. }
        | SessionError::MessageNotFound { .. }
        | SessionError::InvalidRewindTarget { .. } => RpcError::invalid_params(err.to_string()),
        other => crate::internal_error(format!("failed to rewind session: {other}")),
    }
}

fn encode_file_restore_entries(report: &FileRestoreReport) -> Vec<RestoredFileEntry> {
    report
        .entries
        .iter()
        .map(|entry| {
            let (outcome, detail) = match &entry.outcome {
                FileRestoreOutcome::Restored => ("restored", None),
                FileRestoreOutcome::Deleted => ("deleted", None),
                FileRestoreOutcome::SkippedConflict(conflict) => {
                    ("skipped_conflict", Some(format!("{conflict:?}")))
                }
                FileRestoreOutcome::SkippedOversized => ("skipped_oversized", None),
                FileRestoreOutcome::Failed(err) => ("failed", Some(err.clone())),
            };
            RestoredFileEntry {
                path: entry.path.display().to_string(),
                outcome: outcome.to_owned(),
                detail,
            }
        })
        .collect()
}

async fn drive_btw_stream(
    mut stream: AgentEventStream,
    task_cancel: CancellationToken,
    event_bus: &SessionEventBus,
    reply_to: &OutboundWriter,
    session_id: &str,
    id: Option<Value>,
    btw_id: &str,
) {
    let meta = btw_meta(btw_id);
    let mut turn_usage: Option<Usage> = None;
    loop {
        tokio::select! {
            biased;

            () = task_cancel.cancelled() => {
                send_btw_result(reply_to, session_id, id, false, btw_id, "cancelled", None).await;
                return;
            }

            event = stream.next() => match event {
                Some(AgentEvent::TextDelta(text)) if !text.is_empty() => {
                    publish_btw_chunk(event_bus, session_id, "agent_message_chunk", &text, &meta)
                        .await;
                }

                Some(AgentEvent::ThinkingDelta(text)) if !text.is_empty() => {
                    publish_btw_chunk(event_bus, session_id, "agent_thought_chunk", &text, &meta)
                        .await;
                }

                Some(AgentEvent::TurnUsage(usage)) => {
                    *turn_usage.get_or_insert_default() += usage;
                }

                Some(AgentEvent::Done { reason, .. }) => {
                    send_btw_result(
                        reply_to,
                        session_id,
                        id,
                        true,
                        btw_id,
                        map_stop_reason(&reason),
                        turn_usage,
                    )
                    .await;
                    return;
                }

                Some(AgentEvent::Error(message)) => {
                    _ = reply_to.send_error(id, RpcError::internal_error(message)).await;
                    return;
                }

                Some(AgentEvent::PromptRejected { reason }) => {
                    let err = RpcError::internal_error(format!("Blocked by hook: {reason}"));
                    _ = reply_to.send_error(id, err).await;
                    return;
                }

                None => {
                    send_btw_result(reply_to, session_id, id, true, btw_id, "end_turn", turn_usage)
                        .await;
                    return;
                }

                Some(_) => {}
            },
        }
    }
}

fn btw_meta(btw_id: &str) -> Map<String, Value> {
    let mut meta = Map::with_capacity(1);
    meta.insert("btwId".to_owned(), json!(btw_id));
    meta
}

async fn publish_btw_chunk(
    event_bus: &SessionEventBus,
    session_id: &str,
    session_update: &str,
    text: &str,
    meta: &Map<String, Value>,
) {
    let update = json!({
        "sessionUpdate": session_update,
        "content": { "type": "text", "text": text },
    });
    _ = event_bus
        .publish_update_with_meta(session_id, update, Some(meta.clone()))
        .await;
}

async fn send_btw_result(
    reply_to: &OutboundWriter,
    session_id: &str,
    id: Option<Value>,
    ok: bool,
    btw_id: &str,
    stop_reason: &str,
    turn_usage: Option<Usage>,
) {
    let Some(id) = id else {
        return;
    };
    let payload = serde_json::to_value(SessionBtwResult {
        ok,
        btw_id: btw_id.to_owned(),
        stop_reason: Some(stop_reason.to_owned()),
        usage: turn_usage.map(build_prompt_response_usage),
    })
    .expect("serialize btw result");
    _ = send_result_with_writer(reply_to, session_id, id, payload).await;
}
