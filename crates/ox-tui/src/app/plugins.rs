//! Plugin loading, reload, lifecycle, and context snapshot helpers for [`App`].

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use ox_core::context::accumulate_messages_into_snapshot;
use ox_core::message::ContentBlock;
use ox_core::plugin::{
    PluginClient, PluginCommandContext, PluginHint, PluginLifecycleEvent, PluginTaskEvent,
    SessionContextSnapshot,
};
use ox_protocol::plugin::PluginServiceState;
use tokio::sync::mpsc;

use super::types::{PendingSubmit, PluginLoadKind, PluginRestartStatus};
use super::{App, DebugPluginReloader, first_line_compact};
use crate::notices::{Notice, NoticeAction, NoticeSeverity};
use crate::runner::PluginReloader;

const PLUGINS_LOADING_NOTICE_KEY: &str = "plugins.loading";
const PLUGIN_UNAVAILABLE_NOTICE_KEY: &str = "plugin.unavailable";
const PLUGIN_RESTARTING_NOTICE_PREFIX: &str = "plugin.restarting.";
const PLUGIN_SERVICE_NOTICE_PREFIX: &str = "plugin.service.";

impl App {
    #[must_use]
    pub fn with_plugins(mut self, plugins: Vec<Arc<PluginClient>>) -> Self {
        self.replace_plugins(plugins);
        self
    }

    #[must_use]
    pub fn with_plugin_reloader(mut self, reloader: Arc<dyn PluginReloader>) -> Self {
        self.plugin_reloader = Some(DebugPluginReloader(reloader));
        self
    }

    pub fn take_plugin_reloader(&mut self) -> Option<Arc<dyn PluginReloader>> {
        self.plugin_reloader.take().map(|wrapper| wrapper.0)
    }

    #[must_use]
    pub fn with_plugin_hint_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<(String, PluginHint)>,
    ) -> Self {
        self.plugin_hint_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_lifecycle_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    ) -> Self {
        self.plugin_lifecycle_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_task_event_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginTaskEvent>,
    ) -> Self {
        self.plugin_task_event_rx = Some(rx);
        self
    }

    pub fn take_plugin_hint_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<(String, PluginHint)>> {
        self.plugin_hint_rx.take()
    }

    pub fn take_plugin_lifecycle_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>> {
        self.plugin_lifecycle_rx.take()
    }

    pub(crate) fn take_plugin_task_event_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginTaskEvent>> {
        self.plugin_task_event_rx.take()
    }

    #[must_use]
    pub const fn is_loading_plugins(&self) -> bool {
        self.plugin_load_kind.is_some()
    }

    pub(crate) const fn plugin_load_kind(&self) -> Option<PluginLoadKind> {
        self.plugin_load_kind
    }

    #[must_use]
    pub const fn pending_submit(&self) -> Option<&PendingSubmit> {
        self.pending_submit.as_ref()
    }

    pub(crate) fn begin_plugin_load(&mut self, kind: PluginLoadKind) {
        self.plugin_load_kind = Some(kind);
        self.sync_plugin_loading_notice();
        self.sync_plugin_inspector();
    }

    pub(crate) fn finish_plugin_load(&mut self) -> Option<PendingSubmit> {
        self.plugin_load_kind = None;
        self.sync_plugin_loading_notice();
        self.sync_plugin_inspector();
        (!self.is_busy())
            .then(|| self.pending_submit.take())
            .flatten()
    }

    pub(crate) fn queue_pending_submit(
        &mut self,
        content: Vec<ContentBlock>,
        loaded_skills: Vec<String>,
        display_content: Option<Vec<ContentBlock>>,
    ) {
        if let Some(existing) = self.pending_submit.as_mut() {
            if existing.display_content.is_some() || display_content.is_some() {
                let mut existing_display = existing
                    .display_content
                    .take()
                    .unwrap_or_else(|| existing.content.clone());
                let incoming_display = display_content.unwrap_or_else(|| content.clone());
                append_content_blocks(&mut existing_display, incoming_display);
                existing.display_content = Some(existing_display);
            }
            append_content_blocks(&mut existing.content, content);
            for skill in loaded_skills {
                if !existing.loaded_skills.contains(&skill) {
                    existing.loaded_skills.push(skill);
                }
            }
        } else {
            self.pending_submit = Some(PendingSubmit {
                content,
                loaded_skills,
                display_content,
            });
        }
        self.sync_plugin_loading_notice();
    }

    pub(crate) fn cancel_pending_submit(&mut self) -> bool {
        let Some(queued) = self.pending_submit.take() else {
            return false;
        };
        if self.composer.is_empty() {
            self.composer.load_blocks(
                queued.display_content.unwrap_or(queued.content),
                &self.tui_config.glyphs,
            );
        }
        self.sync_plugin_loading_notice();
        true
    }

    fn sync_plugin_loading_notice(&mut self) {
        let Some(kind) = self.plugin_load_kind else {
            self.remove_notice(PLUGINS_LOADING_NOTICE_KEY);
            return;
        };
        let verb = match kind {
            PluginLoadKind::Startup => "Loading plugins",
            PluginLoadKind::Reload => "Reloading plugins",
        };
        let notice = if self.pending_submit.is_some() {
            Notice::new(
                PLUGINS_LOADING_NOTICE_KEY,
                NoticeSeverity::Info,
                format!("{verb} (message queued)..."),
            )
            .with_spinner(true)
            .with_action(NoticeAction::OpenPluginStatus)
            .with_action_hint("Esc to cancel")
        } else {
            Notice::new(
                PLUGINS_LOADING_NOTICE_KEY,
                NoticeSeverity::Info,
                format!("{verb}..."),
            )
            .with_spinner(true)
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
        };
        self.upsert_notice(notice);
    }

    pub fn plugins(&self) -> &[Arc<PluginClient>] {
        &self.session.plugins
    }

    pub fn replace_plugins(&mut self, plugins: Vec<Arc<PluginClient>>) {
        self.restarting_plugins.clear();
        self.reloading_plugins.clear();
        self.restarting_services.clear();
        self.remove_notice_prefix(PLUGIN_RESTARTING_NOTICE_PREFIX);
        self.unavailable_plugin_reasons.clear();
        self.unavailable_plugins = plugins
            .iter()
            .filter(|client| client.is_unavailable())
            .map(|client| client.manifest().name.clone())
            .collect();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.session.plugins = plugins;
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    fn reregister_plugin_commands_and_hints(&mut self, plugins: &[Arc<PluginClient>]) {
        let healthy: Vec<Arc<PluginClient>> = plugins
            .iter()
            .filter(|client| {
                !client.is_unavailable()
                    && !self.unavailable_plugins.contains(&client.manifest().name)
            })
            .cloned()
            .collect();
        self.commands.clear_plugin_commands();
        _ = self.commands.register_plugin_commands(&healthy);
        for client in &healthy {
            let manifest = client.manifest();
            for hint in &manifest.hints {
                if let Err(reason) = self.hint_engine.register_plugin_hint(&manifest.name, hint) {
                    tracing::warn!(
                        plugin = %manifest.name,
                        hint_id = %hint.id,
                        reason,
                        "ignoring invalid plugin manifest hint"
                    );
                }
            }
        }
    }

    #[must_use]
    pub fn active_plugin_restart(&self) -> Option<&PluginRestartStatus> {
        self.restarting_plugins.first()
    }

    pub(crate) fn restarting_plugins(&self) -> &[PluginRestartStatus] {
        &self.restarting_plugins
    }

    pub(crate) fn is_reloading_plugin(&self, plugin: &str) -> bool {
        self.reloading_plugins.contains(plugin)
    }

    pub(crate) fn is_restarting_service(&self, plugin: &str, service: &str) -> bool {
        self.restarting_services
            .iter()
            .any(|(p, s)| p == plugin && s == service)
    }

    pub(crate) fn has_restarting_service_for_plugin(&self, plugin: &str) -> bool {
        self.restarting_services.iter().any(|(p, _)| p == plugin)
    }

    pub(crate) fn has_active_single_restarts(&self) -> bool {
        !self.reloading_plugins.is_empty() || !self.restarting_services.is_empty()
    }

    pub(crate) fn begin_single_plugin_reload(&mut self, plugin: String) {
        _ = self.reloading_plugins.insert(plugin);
        self.sync_plugin_inspector();
    }

    pub(crate) fn fail_single_plugin_prepare(&mut self, target: &str, reason: &str) {
        _ = self.reloading_plugins.remove(target);
        self.sync_plugin_inspector();
        self.push_system_message(format!("failed to reload plugin `{target}`: {reason}"));
    }

    pub(crate) fn begin_service_restart(&mut self, plugin: String, service: String) {
        _ = self.restarting_services.insert((plugin, service));
        self.sync_plugin_inspector();
    }

    pub(crate) fn finish_service_restart(&mut self, plugin: &str, service: &str) {
        self.restarting_services
            .retain(|(p, s)| !(p == plugin && s == service));
        self.sync_plugin_inspector();
    }

    /// Applies the outcome of reloading a single plugin in place without disturbing unrelated
    /// active or unavailable plugins.
    pub fn apply_single_plugin_reload(
        &mut self,
        target: &str,
        client: Option<Arc<PluginClient>>,
        error: Option<&str>,
        retain_existing_on_error: bool,
    ) {
        _ = self.reloading_plugins.remove(target);
        self.restarting_plugins
            .retain(|entry| entry.plugin != target);
        self.restarting_services.retain(|(p, _)| p != target);
        self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{target}"));

        if let Some(new_client) = client {
            let new_name = new_client.manifest().name.clone();
            if let Some(slot) = self.session.plugins.iter_mut().find(|existing| {
                let existing_name = existing.manifest().name.clone();
                existing_name == target || existing_name == new_name
            }) {
                *slot = new_client;
            } else {
                self.session.plugins.push(new_client);
            }
            _ = self.reloading_plugins.remove(&new_name);
            _ = self.unavailable_plugins.remove(target);
            _ = self.unavailable_plugins.remove(&new_name);
            _ = self.unavailable_plugin_reasons.remove(target);
            _ = self.unavailable_plugin_reasons.remove(&new_name);
        } else if error.is_some() && !retain_existing_on_error {
            self.session
                .plugins
                .retain(|existing| existing.manifest().name != target);
        }

        if let Some(err) = error {
            self.mark_plugin_unavailable_with_reason(target.to_owned(), err);
        }

        let plugins = self.session.plugins.clone();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    /// Refreshes plugin commands, service notices, and an open `/plugin` inspector after an
    /// out-of-process `service/restart` completes.
    pub fn refresh_plugin_after_service_restart(&mut self, plugin: &str, service: &str) {
        self.restarting_services
            .retain(|(p, s)| !(p == plugin && s == service));
        let plugins = self.session.plugins.clone();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    #[must_use]
    pub fn unavailable_plugin_count(&self) -> usize {
        self.unavailable_plugins.len()
    }

    #[must_use]
    pub const fn unavailable_plugins(&self) -> &BTreeSet<String> {
        &self.unavailable_plugins
    }

    pub(crate) fn unavailable_plugin_reason(&self, plugin: &str) -> Option<&str> {
        self.unavailable_plugin_reasons
            .get(plugin)
            .map(String::as_str)
    }

    /// Marks `plugin` as unavailable without appending a transcript notice.
    pub fn mark_plugin_unavailable(&mut self, plugin: impl Into<String>) {
        let name = plugin.into();
        self.restarting_plugins.retain(|entry| entry.plugin != name);
        self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{name}"));
        self.remove_notice_prefix(&format!("{PLUGIN_SERVICE_NOTICE_PREFIX}{name}."));
        _ = self.unavailable_plugins.insert(name);
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_inspector();
    }

    pub(crate) fn mark_plugin_unavailable_with_reason(
        &mut self,
        plugin: impl Into<String>,
        reason: &str,
    ) {
        let name = plugin.into();
        let trimmed = reason.trim();
        if !trimmed.is_empty() {
            _ = self
                .unavailable_plugin_reasons
                .insert(name.clone(), trimmed.to_owned());
        }
        self.mark_plugin_unavailable(name);
    }

    pub fn clear_restarting_plugins(&mut self) {
        self.restarting_plugins.clear();
        self.remove_notice_prefix(PLUGIN_RESTARTING_NOTICE_PREFIX);
        self.sync_plugin_inspector();
    }

    pub fn apply_plugin_lifecycle_event(&mut self, event: PluginLifecycleEvent) {
        match event {
            PluginLifecycleEvent::Restarting {
                plugin,
                attempt,
                max_attempts,
            } => {
                if let Some(existing) = self
                    .restarting_plugins
                    .iter_mut()
                    .find(|entry| entry.plugin == plugin)
                {
                    existing.attempt = attempt;
                    existing.max_attempts = max_attempts;
                } else {
                    self.restarting_plugins.push(PluginRestartStatus {
                        plugin: plugin.clone(),
                        attempt,
                        max_attempts,
                    });
                }
                let key = format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}");
                let message =
                    format!("Restarting plugin {plugin} (attempt {attempt}/{max_attempts})...");
                self.upsert_notice(
                    Notice::new(key, NoticeSeverity::Warn, message)
                        .with_spinner(true)
                        .with_action(NoticeAction::OpenPluginStatus)
                        .with_default_action_hint(),
                );
            }

            PluginLifecycleEvent::Restarted { plugin } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
                _ = self.unavailable_plugins.remove(&plugin);
                _ = self.unavailable_plugin_reasons.remove(&plugin);
                self.sync_unavailable_plugins_notice();
                self.sync_plugin_service_notices();
            }

            PluginLifecycleEvent::RestartCancelled { plugin } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
            }

            PluginLifecycleEvent::Unavailable { plugin, reason } => {
                self.restarting_plugins
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
                self.remove_notice_prefix(&format!("{PLUGIN_SERVICE_NOTICE_PREFIX}{plugin}."));
                let summary = summarize_plugin_error(&reason);
                let full_reason = reason.trim();
                _ = self.unavailable_plugin_reasons.insert(
                    plugin.clone(),
                    if full_reason.is_empty() {
                        summary.clone()
                    } else {
                        full_reason.to_owned()
                    },
                );
                if self.unavailable_plugins.insert(plugin.clone()) {
                    let prefix = self.command_prefix();
                    self.transcript.push_system_message(format!(
                        "Plugin `{plugin}` is unavailable ({summary}). Run `{prefix}plugin reload` to restart it, check `ox.log`, run `{prefix}doctor`, or use `{prefix}feedback` to report a bug."
                    ));
                }
                self.sync_unavailable_plugins_notice();
            }
        }
        self.sync_plugin_inspector();
    }

    fn sync_unavailable_plugins_notice(&mut self) {
        let count = self.unavailable_plugins.len();
        if count == 0 {
            self.remove_notice(PLUGIN_UNAVAILABLE_NOTICE_KEY);
            return;
        }
        let noun = crate::pluralize(count, "plugin", "plugins");
        self.upsert_notice(
            Notice::new(
                PLUGIN_UNAVAILABLE_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("{count} {noun} unavailable"),
            )
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint()
            .queued(),
        );
    }

    fn sync_plugin_service_notices(&mut self) {
        self.remove_notice_prefix(PLUGIN_SERVICE_NOTICE_PREFIX);
        let mut pending = Vec::new();
        for client in &self.session.plugins {
            let manifest = client.manifest();
            if client.is_unavailable() || self.unavailable_plugins.contains(&manifest.name) {
                continue;
            }
            for service in &manifest.services {
                let (severity, state_label) = match service.state {
                    PluginServiceState::Ready => continue,
                    PluginServiceState::AuthRequired => (NoticeSeverity::Warn, "auth required"),
                    PluginServiceState::Degraded => (NoticeSeverity::Warn, "degraded"),
                    PluginServiceState::Failed => (NoticeSeverity::Error, "failed"),
                };
                let key = format!(
                    "{PLUGIN_SERVICE_NOTICE_PREFIX}{}.{}",
                    manifest.name, service.name
                );
                let detail = service
                    .error
                    .as_deref()
                    .or(service.summary.as_deref())
                    .and_then(first_line_compact);
                let message = match detail {
                    Some(detail) => {
                        format!(
                            "{}/{}: {state_label} ({detail})",
                            manifest.name, service.name
                        )
                    }
                    None => format!("{}/{}: {state_label}", manifest.name, service.name),
                };
                pending.push(
                    Notice::new(key, severity, message)
                        .with_action(NoticeAction::OpenPluginStatus)
                        .with_default_action_hint()
                        .queued(),
                );
            }
        }
        pending.sort_by_key(|notice| std::cmp::Reverse(notice.severity));
        for notice in pending {
            self.upsert_notice(notice);
        }
    }

    #[must_use]
    pub fn plugin_by_name(&self, name: &str) -> Option<Arc<PluginClient>> {
        self.session
            .plugins
            .iter()
            .find(|client| client.manifest().name == name)
            .cloned()
    }

    #[must_use]
    pub fn session_context_snapshot(&self) -> SessionContextSnapshot {
        let mut snapshot = SessionContextSnapshot {
            model: self.session.model.clone(),
            provider: self.session.provider.clone(),
            session_id: self.session.session_id.clone(),
            context_window: self.usage.context_window,
            latest_context_tokens: self.usage.latest_context_tokens,
            auto_compact_threshold_pct: self.usage.auto_compact_threshold_pct,
            compaction_threshold_tokens: self.usage.compaction_threshold_tokens,
            system_tokens: self.usage.system_tokens,
            instructions_tokens: self.usage.instructions_tokens,
            skills_tokens: self.usage.skills_tokens,
            mcp_index_tokens: self.usage.mcp_index_tokens,
            tool_schema_tokens: self.usage.tool_schema_tokens,
            tool_count: self.usage.tool_count,
            session_input_tokens: self.usage.usage.input_tokens,
            session_cache_read_tokens: self.usage.usage.cache_read_tokens,
            session_cache_write_tokens: self.usage.usage.cache_write_tokens,
            ..SessionContextSnapshot::default()
        };
        accumulate_messages_into_snapshot(
            &self.transcript.messages,
            self.transcript.has_leading_compaction_summary,
            &mut snapshot,
        );
        snapshot
    }

    /// Populates `render` with body dimensions, glyphs, and theme palette when `viewport` is
    /// `Some((width, height))`.
    #[must_use]
    pub fn plugin_command_context(&self, viewport: Option<(u16, u16)>) -> PluginCommandContext {
        let render = viewport.and_then(|size| {
            let (body_w, body_h) = crate::render::plugin_render::plugin_view_body_size(size);
            serde_json::to_value(crate::render::plugin_render::render_context_from_app(
                self, body_w, body_h,
            ))
            .ok()
        });
        PluginCommandContext {
            session_id: self.session.session_id.clone(),
            cwd: self.session.cwd.as_deref().map(PathBuf::from),
            model: Some(self.session.model.clone()),
            provider: self.session.provider.clone(),
            session_context: Some(self.session_context_snapshot()),
            render,
        }
    }
}

fn append_content_blocks(existing: &mut Vec<ContentBlock>, incoming: Vec<ContentBlock>) {
    let mut incoming = incoming.into_iter();
    if let (Some(ContentBlock::Text { text: prev }), Some(ContentBlock::Text { text: next })) =
        (existing.last_mut(), incoming.as_slice().first())
    {
        prev.push_str("\n\n");
        prev.push_str(next);
        _ = incoming.next();
    } else if !existing.is_empty() && !incoming.as_slice().is_empty() {
        existing.push(ContentBlock::Text {
            text: "\n\n".to_owned(),
        });
    }
    existing.extend(incoming);
}

fn summarize_plugin_error(reason: &str) -> String {
    first_line_compact(reason).unwrap_or_else(|| "restart failed".to_owned())
}
