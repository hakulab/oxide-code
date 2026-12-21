//! Background plugin task tracking and notification handling.

use std::path::PathBuf;

use ox_core::mailbox::{AgentMailbox, MailboxError, ROOT_PEER_ID};
use ox_core::plugin::{
    HOST_METHOD_LOG, HostLogParams, METHOD_TASK_FINISHED, METHOD_TASK_OUTPUT, METHOD_TASK_STARTED,
    PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskStartedParams,
};
use serde_json::Value;

use super::{WorkspaceHostCallback, emit_plugin_log};

#[derive(Debug, Clone)]
pub(super) struct ActivePluginTask {
    kind: String,
    label: String,
    output_path: Option<PathBuf>,
    agent_id: String,
}

impl WorkspaceHostCallback {
    pub(crate) fn fail_plugin_tasks(&self, plugin_name: &str, reason: &str) {
        let (orphaned, mailbox) = {
            let mut state = self.write_state();
            let keys: Vec<(String, String)> = state
                .active_tasks
                .keys()
                .filter(|(plugin, _)| plugin == plugin_name)
                .cloned()
                .collect();
            let orphaned = keys
                .into_iter()
                .filter_map(|key| state.active_tasks.remove(&key).map(|task| (key, task)))
                .collect();
            (orphaned, state.mailbox.clone())
        };
        self.fail_orphaned_tasks(orphaned, mailbox.as_deref(), reason);
    }

    pub(crate) fn fail_all_tasks(&self, reason: &str) {
        let (orphaned, mailbox) = {
            let mut state = self.write_state();
            let orphaned = std::mem::take(&mut state.active_tasks)
                .into_iter()
                .collect();
            (orphaned, state.mailbox.clone())
        };
        self.fail_orphaned_tasks(orphaned, mailbox.as_deref(), reason);
    }

    pub(super) fn handle_notification_for(&self, plugin_name: &str, method: &str, params: Value) {
        match method {
            HOST_METHOD_LOG => {
                if let Ok(log_params) = serde_json::from_value::<HostLogParams>(params) {
                    emit_plugin_log(&log_params);
                }
            }

            METHOD_TASK_STARTED => match serde_json::from_value::<TaskStartedParams>(params) {
                Ok(started) => self.handle_task_started(plugin_name, started),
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
                Ok(finished) => self.handle_task_finished(plugin_name, finished),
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
        orphaned: Vec<((String, String), ActivePluginTask)>,
        mailbox: Option<&AgentMailbox>,
        reason: &str,
    ) {
        for ((plugin_name, task_id), task) in orphaned {
            let params = TaskFinishedParams {
                task_id,
                state: TaskFinalState::Failed,
                exit_code: None,
                summary: Some(reason.to_owned()),
            };
            if let Some(mailbox) = mailbox {
                deliver_task_completion(mailbox, &plugin_name, Some(&task), &params);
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

    fn handle_task_started(&self, plugin_name: &str, params: TaskStartedParams) {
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
            .unwrap_or(ROOT_PEER_ID)
            .to_owned();
        let entry = ActivePluginTask {
            kind: params.kind.clone(),
            label: params.label.clone(),
            output_path: params.output_path.clone(),
            agent_id,
        };
        _ = self
            .write_state()
            .active_tasks
            .insert((plugin_name.to_owned(), params.task_id.clone()), entry);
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

    fn handle_task_finished(&self, plugin_name: &str, params: TaskFinishedParams) {
        if params.task_id.trim().is_empty() {
            tracing::debug!(
                plugin = plugin_name,
                "ignoring task/finished notification with empty task_id"
            );
            return;
        }
        let (task, mailbox) = {
            let mut state = self.write_state();
            let task = state
                .active_tasks
                .remove(&(plugin_name.to_owned(), params.task_id.clone()));
            (task, state.mailbox.clone())
        };
        if let Some(mailbox) = &mailbox {
            deliver_task_completion(mailbox, plugin_name, task.as_ref(), &params);
        }
        self.emit_task_event(PluginTaskEvent::Finished {
            plugin_name: plugin_name.to_owned(),
            params,
        });
    }
}

fn deliver_task_completion(
    mailbox: &AgentMailbox,
    plugin_name: &str,
    task: Option<&ActivePluginTask>,
    params: &TaskFinishedParams,
) {
    let target = task.map_or(ROOT_PEER_ID, |entry| entry.agent_id.as_str());
    let from = format!("plugin:{plugin_name}");
    let body = format_task_completion(task, params);
    match mailbox.send(&from, target, &body) {
        Ok(_) => {}
        Err(MailboxError::UnknownPeer(_)) if target != ROOT_PEER_ID => {
            if let Err(err) = mailbox.send(&from, ROOT_PEER_ID, body) {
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
