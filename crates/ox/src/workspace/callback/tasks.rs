//! Background plugin task tracking and notification handling.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ox_core::mailbox::{AgentMailbox, MailboxError, ROOT_PEER_ID, peer_name_from_agent_id};
use ox_core::message::{BackgroundNotification, BackgroundTaskNotification};
use ox_core::plugin::{
    AUTH_CHALLENGE_NOTICE_KEY, AuthChallengeParams, HOST_METHOD_LOG, HOST_METHOD_NOTICE,
    HOST_METHOD_STANDING_STATE, HostLogParams, HostNoticeParams, HostStandingStateParams,
    METHOD_AUTH_CHALLENGE, METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED,
    PluginClient, PluginNoticeSeverity, PluginTaskEvent, TaskFinalState, TaskFinishedParams,
    TaskOutputParams, TaskStartedParams,
};
use serde_json::Value;

use super::{WorkspaceHostCallback, emit_plugin_log};

#[derive(Debug, Clone)]
pub(super) struct ActivePluginTask {
    kind: String,
    label: String,
    output_path: Option<PathBuf>,
    peer: String,
    session_id: Option<String>,
    started_at: Instant,
}

impl WorkspaceHostCallback {
    pub(crate) fn fail_client_tasks(&self, client: &Arc<PluginClient>, reason: &str) {
        let instance_id = self
            .write_state()
            .plugin_instances
            .remove(&(Arc::as_ptr(client) as usize));
        if let Some(instance_id) = instance_id {
            self.fail_instance_tasks(instance_id, reason);
        }
    }

    pub(super) fn fail_instance_tasks(&self, instance_id: u64, reason: &str) {
        self.fail_tasks_where(reason, |(id, _, _)| *id == instance_id);
    }

    #[cfg(test)]
    pub(crate) fn fail_plugin_tasks(&self, plugin_name: &str, reason: &str) {
        self.fail_tasks_where(reason, |(_, plugin, _)| plugin == plugin_name);
    }

    #[cfg(test)]
    pub(crate) fn fail_all_tasks(&self, reason: &str) {
        self.fail_tasks_where(reason, |_| true);
    }

    fn fail_tasks_where(
        &self,
        reason: &str,
        mut predicate: impl FnMut(&(u64, String, String)) -> bool,
    ) {
        let orphaned = {
            let mut state = self.write_state();
            let keys: Vec<(u64, String, String)> = state
                .active_tasks
                .keys()
                .filter(|key| predicate(key))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| state.active_tasks.remove(&key).map(|task| (key, task)))
                .collect()
        };
        self.fail_orphaned_tasks(orphaned, reason);
    }

    pub(super) fn handle_notification_for(
        &self,
        instance_id: u64,
        configured_plugin_name: &str,
        plugin_name: &str,
        method: &str,
        params: Value,
    ) {
        match method {
            HOST_METHOD_LOG => {
                if let Ok(log_params) = serde_json::from_value::<HostLogParams>(params) {
                    emit_plugin_log(&log_params);
                }
            }

            HOST_METHOD_STANDING_STATE => {
                match serde_json::from_value::<HostStandingStateParams>(params) {
                    Ok(state) => {
                        self.update_standing_state_for(instance_id, state.active_count);
                    }
                    Err(err) => {
                        tracing::debug!(
                            plugin = configured_plugin_name,
                            error = %err,
                            "ignoring malformed host/standing_state notification"
                        );
                    }
                }
            }

            HOST_METHOD_NOTICE => match serde_json::from_value::<HostNoticeParams>(params) {
                Ok(notice) => {
                    _ = self.emit_notice(instance_id, plugin_name, notice);
                }
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed host/notice notification"
                    );
                }
            },

            METHOD_AUTH_CHALLENGE => match serde_json::from_value::<AuthChallengeParams>(params) {
                Ok(challenge) => {
                    let message = format_auth_challenge_notice(&challenge);
                    _ = self.emit_notice(
                        instance_id,
                        plugin_name,
                        HostNoticeParams {
                            key: AUTH_CHALLENGE_NOTICE_KEY.to_owned(),
                            message: Some(message),
                            started_at_ms: None,
                            severity: PluginNoticeSeverity::Accent,
                            session_id: None,
                        },
                    );
                }
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed auth/challenge notification"
                    );
                }
            },

            METHOD_TASK_STARTED => match serde_json::from_value::<TaskStartedParams>(params) {
                Ok(started) => self.handle_task_started(instance_id, plugin_name, started),
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed task/started notification"
                    );
                }
            },

            METHOD_TASK_OUTPUT => match serde_json::from_value::<TaskOutputParams>(params) {
                Ok(output) => self.handle_task_output(plugin_name, output),
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed task/output notification"
                    );
                }
            },

            METHOD_TASK_FINISHED => match serde_json::from_value::<TaskFinishedParams>(params) {
                Ok(finished) => self.handle_task_finished(instance_id, plugin_name, finished),
                Err(err) => {
                    tracing::debug!(
                        plugin = plugin_name,
                        error = %err,
                        "ignoring malformed task/finished notification"
                    );
                }
            },

            _ => {}
        }
    }

    fn fail_orphaned_tasks(
        &self,
        orphaned: Vec<((u64, String, String), ActivePluginTask)>,
        reason: &str,
    ) {
        for ((_, plugin_name, task_id), task) in orphaned {
            let params = TaskFinishedParams {
                task_id,
                state: TaskFinalState::Failed,
                exit_code: None,
                summary: Some(reason.to_owned()),
                session_id: task.session_id.clone(),
            };
            if let Some(mailbox) = self.resolve_mailbox(task.session_id.as_deref()) {
                deliver_task_completion(&mailbox, &plugin_name, Some(&task), &params);
            }
            self.emit_task_event(PluginTaskEvent::Finished {
                plugin_name,
                params,
            });
        }
    }

    fn emit_task_event(&self, event: PluginTaskEvent) {
        if let Some(tx) = &self.task_event_tx {
            _ = tx.send(event);
        }
    }

    fn handle_task_started(&self, instance_id: u64, plugin_name: &str, params: TaskStartedParams) {
        if params.task_id.trim().is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring task/started notification with empty task_id"
            );
            return;
        }
        let agent_id = params
            .agent_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(ROOT_PEER_ID);
        let entry = ActivePluginTask {
            kind: params.kind.clone(),
            label: params.label.clone(),
            output_path: params.output_path.clone(),
            peer: peer_name_from_agent_id(agent_id)
                .unwrap_or(agent_id)
                .to_owned(),
            session_id: params.session_id.clone(),
            started_at: Instant::now(),
        };
        _ = self.write_state().active_tasks.insert(
            (instance_id, plugin_name.to_owned(), params.task_id.clone()),
            entry,
        );
        self.emit_task_event(PluginTaskEvent::Started {
            plugin_name: plugin_name.to_owned(),
            params,
        });
    }

    fn handle_task_output(&self, plugin_name: &str, params: TaskOutputParams) {
        if params.task_id.trim().is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring task/output notification with empty task_id"
            );
            return;
        }
        self.emit_task_event(PluginTaskEvent::Output {
            plugin_name: plugin_name.to_owned(),
            params,
        });
    }

    fn handle_task_finished(
        &self,
        instance_id: u64,
        plugin_name: &str,
        params: TaskFinishedParams,
    ) {
        if params.task_id.trim().is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring task/finished notification with empty task_id"
            );
            return;
        }
        let task = self.write_state().active_tasks.remove(&(
            instance_id,
            plugin_name.to_owned(),
            params.task_id.clone(),
        ));
        let mailbox = self.resolve_mailbox(
            task.as_ref()
                .and_then(|t| t.session_id.as_deref())
                .or(params.session_id.as_deref()),
        );
        if let Some(mailbox) = &mailbox {
            deliver_task_completion(mailbox, plugin_name, task.as_ref(), &params);
        }
        self.emit_task_event(PluginTaskEvent::Finished {
            plugin_name: plugin_name.to_owned(),
            params,
        });
    }
}

pub(crate) fn format_auth_challenge_notice(challenge: &AuthChallengeParams) -> String {
    let mut parts = Vec::with_capacity(3);
    let msg = challenge.message.trim();
    if !msg.is_empty() {
        parts.push(msg.to_owned());
    }
    if let Some(url) = challenge
        .verification_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        && !msg.contains(url)
    {
        parts.push(format!("URL: {url}"));
    }
    if let Some(code) = challenge
        .user_code
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
        && !msg.contains(code)
    {
        parts.push(format!("Code: {code}"));
    }
    if parts.is_empty() {
        "Provider authentication requires action.".to_owned()
    } else {
        parts.join(" | ")
    }
}

fn deliver_task_completion(
    mailbox: &AgentMailbox,
    plugin_name: &str,
    task: Option<&ActivePluginTask>,
    params: &TaskFinishedParams,
) {
    let target = task.map_or(ROOT_PEER_ID, |entry| entry.peer.as_str());
    let from = format!("plugin:{plugin_name}");
    let body = format_task_completion(task, params);
    let notification = BackgroundNotification::Task(build_task_notification(task, params));
    match mailbox.send_background_notification(&from, target, &body, notification.clone()) {
        Ok(_) => {}
        Err(MailboxError::UnknownPeer(_)) if target != ROOT_PEER_ID => {
            if let Err(err) =
                mailbox.send_background_notification(&from, ROOT_PEER_ID, body, notification)
            {
                tracing::debug!(
                    plugin = plugin_name,
                    task_id = %params.task_id,
                    target = ROOT_PEER_ID,
                    error = %err,
                    "failed to deliver background task completion fallback to root mailbox"
                );
            }
        }
        Err(err) => {
            tracing::debug!(
                plugin = plugin_name,
                task_id = %params.task_id,
                target,
                error = %err,
                "failed to deliver background task completion to mailbox"
            );
        }
    }
}

fn build_task_notification(
    task: Option<&ActivePluginTask>,
    params: &TaskFinishedParams,
) -> BackgroundTaskNotification {
    let detail = params
        .summary
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let duration_ms =
        task.map(|entry| u64::try_from(entry.started_at.elapsed().as_millis()).unwrap_or(u64::MAX));
    BackgroundTaskNotification {
        task_id: params.task_id.clone(),
        kind: task.map_or_else(|| "task".to_owned(), |entry| entry.kind.clone()),
        label: task.map_or_else(|| params.task_id.clone(), |entry| entry.label.clone()),
        status: params.state,
        exit_code: params.exit_code,
        duration_ms,
        detail,
        output_path: task
            .and_then(|entry| entry.output_path.as_deref())
            .map(|path| path.display().to_string()),
    }
}

fn format_task_completion(task: Option<&ActivePluginTask>, params: &TaskFinishedParams) -> String {
    let state_label = match params.state {
        TaskFinalState::Completed => "completed",
        TaskFinalState::Failed => "failed",
        TaskFinalState::Cancelled => "cancelled",
    };
    let task_id = &params.task_id;
    let exit_suffix = params
        .exit_code
        .map_or_else(String::new, |code| format!(" (exit code {code})"));
    let mut lines = Vec::with_capacity(3);
    if let Some(entry) = task {
        let kind = &entry.kind;
        let label = &entry.label;
        lines.push(format!(
            "Background {kind} task `{task_id}` ({label}) {state_label}{exit_suffix}."
        ));
    } else {
        lines.push(format!(
            "Background task `{task_id}` {state_label}{exit_suffix}."
        ));
    }
    if let Some(summary) = params.summary.as_deref().map(str::trim)
        && !summary.is_empty()
    {
        lines.push(format!("Summary: {summary}"));
    }
    if let Some(output_path) = task.and_then(|entry| entry.output_path.as_deref()) {
        let output_path = output_path.display();
        lines.push(format!("Output log: {output_path}"));
    }
    lines.join("\n")
}
