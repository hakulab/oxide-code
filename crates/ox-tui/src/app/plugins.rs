//! Plugin loading, reload, lifecycle, and context snapshot helpers for [`App`].

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use ox_core::context::accumulate_messages_into_snapshot;
use ox_core::message::ContentBlock;
use ox_core::plugin::{
    PluginClient, PluginCommandContext, PluginHint, PluginLifecycleEvent, PluginNoticeEvent,
    PluginNoticeSeverity, PluginTaskEvent, SessionContextSnapshot,
};
use ox_protocol::plugin::PluginServiceState;
use tokio::sync::mpsc;

use super::types::{PendingPluginUiRequest, PendingSubmit, PluginLoadKind, PluginRestartStatus};
use super::{App, DebugOpaque, first_line_compact};
use crate::notices::{Notice, NoticeAction, NoticeSeverity};
use crate::runner::PluginReloader;

const PLUGINS_LOADING_NOTICE_KEY: &str = "plugins.loading";
const PLUGIN_UNAVAILABLE_NOTICE_KEY: &str = "plugin.unavailable";
const PLUGIN_RESTARTING_NOTICE_PREFIX: &str = "plugin.restarting.";
const PLUGIN_SERVICE_NOTICE_PREFIX: &str = "plugin.service.";
const PLUGIN_NOTICE_PREFIX: &str = "plugin.notice.";

pub(super) fn plugin_notice_key(plugin_name: &str, key: &str) -> String {
    let trimmed = key.trim();
    format!("{PLUGIN_NOTICE_PREFIX}{plugin_name}.{trimmed}")
}

impl App {
    #[must_use]
    pub fn with_plugins(mut self, plugins: Vec<Arc<PluginClient>>) -> Self {
        self.replace_plugins(plugins);
        self
    }

    #[must_use]
    pub fn with_plugin_reloader(mut self, reloader: Arc<dyn PluginReloader>) -> Self {
        self.plugins.reloader = Some(DebugOpaque(reloader));
        self
    }

    pub fn take_plugin_reloader(&mut self) -> Option<Arc<dyn PluginReloader>> {
        self.plugins.reloader.take().map(|wrapper| wrapper.0)
    }

    #[must_use]
    pub fn with_plugin_hint_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<(String, PluginHint)>,
    ) -> Self {
        self.plugins.hint_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_ui_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PendingPluginUiRequest>,
    ) -> Self {
        self.plugins.ui_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_lifecycle_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginLifecycleEvent>,
    ) -> Self {
        self.plugins.lifecycle_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_task_event_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginTaskEvent>,
    ) -> Self {
        self.plugins.task_event_rx = Some(rx);
        self
    }

    #[must_use]
    pub fn with_plugin_notice_receiver(
        mut self,
        rx: mpsc::UnboundedReceiver<PluginNoticeEvent>,
    ) -> Self {
        self.plugins.notice_rx = Some(rx);
        self
    }

    pub fn take_plugin_hint_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<(String, PluginHint)>> {
        self.plugins.hint_rx.take()
    }

    pub(crate) fn take_plugin_ui_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PendingPluginUiRequest>> {
        self.plugins.ui_rx.take()
    }

    pub fn take_plugin_lifecycle_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>> {
        self.plugins.lifecycle_rx.take()
    }

    pub(crate) fn take_plugin_task_event_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginTaskEvent>> {
        self.plugins.task_event_rx.take()
    }

    pub(crate) fn take_plugin_notice_receiver(
        &mut self,
    ) -> Option<mpsc::UnboundedReceiver<PluginNoticeEvent>> {
        self.plugins.notice_rx.take()
    }

    pub fn apply_plugin_notice_event(&mut self, event: &PluginNoticeEvent) {
        if event.params.key == ox_core::plugin::AUTH_CHALLENGE_NOTICE_KEY
            && self.auth_login_plugin.as_deref() != Some(event.plugin_name.as_str())
        {
            return;
        }
        let key = plugin_notice_key(&event.plugin_name, &event.params.key);
        let severity = match event.params.severity {
            PluginNoticeSeverity::Info => NoticeSeverity::Info,
            PluginNoticeSeverity::Warn => NoticeSeverity::Warn,
            PluginNoticeSeverity::Error => NoticeSeverity::Error,
            PluginNoticeSeverity::Accent => NoticeSeverity::Accent,
        };
        self.apply_keyed_notice(
            key,
            severity,
            event.params.message.as_deref(),
            event.params.started_at_ms,
        );
    }

    #[must_use]
    pub const fn is_loading_plugins(&self) -> bool {
        self.plugins.load_kind.is_some()
    }

    pub(crate) const fn plugin_load_kind(&self) -> Option<PluginLoadKind> {
        self.plugins.load_kind
    }

    #[must_use]
    pub fn pending_submit(&self) -> Option<&PendingSubmit> {
        self.sessions.root().pending_submit.as_ref()
    }

    pub(crate) fn begin_plugin_load(&mut self, kind: PluginLoadKind) {
        self.plugins.load_kind = Some(kind);
        self.sync_plugin_loading_notice();
        self.sync_plugin_inspector();
    }

    pub(crate) fn finish_plugin_load(&mut self) -> Option<PendingSubmit> {
        self.plugins.load_kind = None;
        self.sync_plugin_loading_notice();
        self.sync_plugin_inspector();
        (!self.root_is_busy())
            .then(|| self.sessions.root_mut().pending_submit.take())
            .flatten()
    }

    pub(crate) fn queue_pending_submit(
        &mut self,
        content: Vec<ContentBlock>,
        context_tags: Vec<String>,
        display_content: Option<Vec<ContentBlock>>,
    ) {
        if let Some(existing) = self.sessions.root_mut().pending_submit.as_mut() {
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
            for tag in context_tags {
                if !existing.context_tags.contains(&tag) {
                    existing.context_tags.push(tag);
                }
            }
        } else {
            self.sessions.root_mut().pending_submit = Some(PendingSubmit {
                content,
                context_tags,
                display_content,
            });
        }
        self.sync_plugin_loading_notice();
    }

    pub(crate) fn cancel_pending_submit(&mut self) -> bool {
        let Some(queued) = self.sessions.root_mut().pending_submit.take() else {
            return false;
        };
        let session = self.sessions.root_mut();
        if session.composer.is_empty() {
            let blocks = queued.display_content.unwrap_or(queued.content);
            session.load_composer_blocks(blocks, &self.tui_config.glyphs);
        }
        self.sync_plugin_loading_notice();
        true
    }

    fn sync_plugin_loading_notice(&mut self) {
        let Some(kind) = self.plugins.load_kind else {
            self.remove_notice(PLUGINS_LOADING_NOTICE_KEY);
            return;
        };
        let verb = match kind {
            PluginLoadKind::Startup => "Loading plugins",
            PluginLoadKind::Reload => "Reloading plugins",
        };
        let prefix = self.command_prefix();
        let notice = if self.sessions.root().pending_submit.is_some() {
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
            .with_default_action_hint_for_prefix(prefix)
        };
        self.upsert_notice(notice);
    }

    pub fn plugins(&self) -> &[Arc<PluginClient>] {
        &self.env.plugins
    }

    pub(crate) fn clear_plugin_notices(&mut self) {
        self.remove_notice_prefix(PLUGIN_NOTICE_PREFIX);
    }

    pub fn replace_plugins(&mut self, plugins: Vec<Arc<PluginClient>>) {
        self.plugins.restarting.clear();
        self.plugins.reloading.clear();
        self.plugins.restarting_services.clear();
        self.remove_notice_prefix(PLUGIN_RESTARTING_NOTICE_PREFIX);
        self.clear_plugin_notices();
        self.plugins.unavailable = plugins
            .iter()
            .filter(|client| client.is_unavailable())
            .map(|client| (client.manifest().name.clone(), None))
            .collect();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.env.plugins = plugins;
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    fn reregister_plugin_commands_and_hints(&mut self, plugins: &[Arc<PluginClient>]) {
        let healthy: Vec<Arc<PluginClient>> = plugins
            .iter()
            .filter(|client| !self.is_client_unavailable(client))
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
        self.plugins.restarting.first()
    }

    pub(crate) fn restarting_plugins(&self) -> &[PluginRestartStatus] {
        &self.plugins.restarting
    }

    pub(crate) fn is_reloading_plugin(&self, plugin: &str) -> bool {
        self.plugins.reloading.contains(plugin)
    }

    pub(crate) fn is_restarting_service(&self, plugin: &str, service: &str) -> bool {
        self.plugins
            .restarting_services
            .iter()
            .any(|(p, s)| p == plugin && s == service)
    }

    pub(crate) fn has_restarting_service_for_plugin(&self, plugin: &str) -> bool {
        self.plugins
            .restarting_services
            .iter()
            .any(|(p, _)| p == plugin)
    }

    pub(crate) fn has_active_single_restarts(&self) -> bool {
        !self.plugins.reloading.is_empty() || !self.plugins.restarting_services.is_empty()
    }

    pub(crate) fn begin_single_plugin_reload(&mut self, plugin: String) {
        _ = self.plugins.reloading.insert(plugin);
        self.sync_plugin_inspector();
    }

    pub(crate) fn fail_single_plugin_prepare(&mut self, target: &str, reason: &str) {
        _ = self.plugins.reloading.remove(target);
        self.sync_plugin_inspector();
        self.push_system_message(format!("failed to reload plugin `{target}`: {reason}"));
    }

    pub(crate) fn begin_service_restart(&mut self, plugin: String, service: String) {
        _ = self.plugins.restarting_services.insert((plugin, service));
        self.sync_plugin_inspector();
    }

    pub(crate) fn finish_service_restart(&mut self, plugin: &str, service: &str) {
        self.plugins
            .restarting_services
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
        _ = self.plugins.reloading.remove(target);
        self.plugins
            .restarting
            .retain(|entry| entry.plugin != target);
        self.plugins
            .restarting_services
            .retain(|(p, _)| p != target);
        self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{target}"));
        self.remove_notice_prefix(&format!("{PLUGIN_NOTICE_PREFIX}{target}."));

        if let Some(new_client) = client {
            let new_name = new_client.manifest().name.clone();
            if new_name != target {
                self.remove_notice_prefix(&format!("{PLUGIN_NOTICE_PREFIX}{new_name}."));
            }
            if let Some(slot) = self.env.plugins.iter_mut().find(|existing| {
                let existing_name = existing.manifest().name.clone();
                existing_name == target || existing_name == new_name
            }) {
                *slot = new_client;
            } else {
                self.env.plugins.push(new_client);
            }
            _ = self.plugins.reloading.remove(&new_name);
            _ = self.plugins.unavailable.remove(target);
            _ = self.plugins.unavailable.remove(&new_name);
        } else if error.is_some() && !retain_existing_on_error {
            self.env
                .plugins
                .retain(|existing| existing.manifest().name != target);
        }

        if let Some(err) = error {
            self.mark_plugin_unavailable_with_reason(target.to_owned(), err);
        }

        let plugins = self.env.plugins.clone();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    /// Refreshes plugin commands, service notices, and an open `/plugin` inspector after an
    /// out-of-process `service/restart` completes.
    pub fn refresh_plugin_after_service_restart(&mut self, plugin: &str, service: &str) {
        self.plugins
            .restarting_services
            .retain(|(p, s)| !(p == plugin && s == service));
        let plugins = self.env.plugins.clone();
        self.reregister_plugin_commands_and_hints(&plugins);
        self.sync_plugin_service_notices();
        self.sync_plugin_inspector();
    }

    #[must_use]
    pub fn unavailable_plugin_count(&self) -> usize {
        self.plugins.unavailable.len()
    }

    #[must_use]
    pub const fn unavailable_plugins(&self) -> &BTreeMap<String, Option<String>> {
        &self.plugins.unavailable
    }

    #[must_use]
    pub(crate) fn is_plugin_unavailable(&self, plugin: &str) -> bool {
        self.plugins.unavailable.contains_key(plugin)
    }

    #[must_use]
    pub(crate) fn is_client_unavailable(&self, client: &PluginClient) -> bool {
        client.is_unavailable() || self.is_plugin_unavailable(&client.manifest().name)
    }

    pub(crate) fn unavailable_plugin_reason(&self, plugin: &str) -> Option<&str> {
        self.plugins
            .unavailable
            .get(plugin)
            .and_then(Option::as_deref)
    }

    pub(crate) fn plugin_unavailable_reason(&self, client: &PluginClient) -> Option<Cow<'_, str>> {
        let manifest = client.manifest();
        self.unavailable_plugin_reason(&manifest.name)
            .map(Cow::Borrowed)
            .or_else(|| client.unavailable_reason().map(Cow::Owned))
    }

    /// Marks `plugin` as unavailable without appending a transcript notice.
    pub fn mark_plugin_unavailable(&mut self, plugin: impl Into<String>) {
        self.mark_plugin_unavailable_with_reason(plugin, "");
    }

    pub(crate) fn mark_plugin_unavailable_with_reason(
        &mut self,
        plugin: impl Into<String>,
        reason: &str,
    ) {
        let name = plugin.into();
        self.clear_plugin_active_notices(&name);
        let trimmed = reason.trim();
        let entry = self.plugins.unavailable.entry(name).or_insert(None);
        if !trimmed.is_empty() {
            *entry = Some(trimmed.to_owned());
        }
        self.sync_unavailable_plugins_notice();
        self.sync_plugin_inspector();
    }

    fn clear_plugin_active_notices(&mut self, name: &str) {
        self.plugins.restarting.retain(|entry| entry.plugin != name);
        self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{name}"));
        self.remove_notice_prefix(&format!("{PLUGIN_SERVICE_NOTICE_PREFIX}{name}."));
        self.remove_notice_prefix(&format!("{PLUGIN_NOTICE_PREFIX}{name}."));
    }

    pub fn clear_restarting_plugins(&mut self) {
        self.plugins.restarting.clear();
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
                self.remove_notice_prefix(&format!("{PLUGIN_NOTICE_PREFIX}{plugin}."));
                if let Some(existing) = self
                    .plugins
                    .restarting
                    .iter_mut()
                    .find(|entry| entry.plugin == plugin)
                {
                    existing.attempt = attempt;
                    existing.max_attempts = max_attempts;
                } else {
                    self.plugins.restarting.push(PluginRestartStatus {
                        plugin: plugin.clone(),
                        attempt,
                        max_attempts,
                    });
                }
                let key = format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}");
                let message =
                    format!("Restarting plugin {plugin} (attempt {attempt}/{max_attempts})...");
                let prefix = self.command_prefix();
                self.upsert_notice(
                    Notice::new(key, NoticeSeverity::Warn, message)
                        .with_spinner(true)
                        .with_action(NoticeAction::OpenPluginStatus)
                        .with_default_action_hint_for_prefix(prefix),
                );
            }

            PluginLifecycleEvent::Restarted { plugin } => {
                self.plugins
                    .restarting
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
                _ = self.plugins.unavailable.remove(&plugin);
                self.sync_unavailable_plugins_notice();
                self.sync_plugin_service_notices();
            }

            PluginLifecycleEvent::RestartCancelled { plugin } => {
                self.plugins
                    .restarting
                    .retain(|entry| entry.plugin != plugin);
                self.remove_notice(&format!("{PLUGIN_RESTARTING_NOTICE_PREFIX}{plugin}"));
            }

            PluginLifecycleEvent::Unavailable { plugin, reason } => {
                self.clear_plugin_active_notices(&plugin);
                let summary = summarize_plugin_error(&reason);
                let full_reason = reason.trim();
                let stored_reason = if full_reason.is_empty() {
                    summary.clone()
                } else {
                    full_reason.to_owned()
                };
                let was_new = self
                    .plugins
                    .unavailable
                    .insert(plugin.clone(), Some(stored_reason))
                    .is_none();
                if was_new {
                    let prefix = self.command_prefix();
                    self.active_session_mut()
                        .transcript
                        .push_system_message(format!(
                        "Plugin `{plugin}` is unavailable ({summary}). Run `{prefix}plugin reload` to restart it, check `ox.log`, run `{prefix}doctor`, or use `{prefix}feedback` to report a bug."
                    ));
                }
                self.sync_unavailable_plugins_notice();
            }
        }
        self.sync_plugin_inspector();
    }

    fn sync_unavailable_plugins_notice(&mut self) {
        let count = self.plugins.unavailable.len();
        if count == 0 {
            self.remove_notice(PLUGIN_UNAVAILABLE_NOTICE_KEY);
            return;
        }
        let noun = crate::pluralize(count, "plugin", "plugins");
        let prefix = self.command_prefix();
        self.upsert_notice(
            Notice::new(
                PLUGIN_UNAVAILABLE_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("{count} {noun} unavailable"),
            )
            .with_action(NoticeAction::OpenPluginStatus)
            .with_default_action_hint_for_prefix(prefix)
            .queued(),
        );
    }

    fn sync_plugin_service_notices(&mut self) {
        self.remove_notice_prefix(PLUGIN_SERVICE_NOTICE_PREFIX);
        let prefix = self.command_prefix();
        let mut pending = Vec::new();
        for client in &self.env.plugins {
            if self.is_client_unavailable(client) {
                continue;
            }
            let manifest = client.manifest();
            for service in &manifest.services {
                let (severity, state_label) = match service.state {
                    PluginServiceState::Ready => continue,
                    PluginServiceState::AuthRequired => (NoticeSeverity::Warn, "auth required"),
                    PluginServiceState::Degraded => (NoticeSeverity::Warn, "degraded"),
                    PluginServiceState::Failed => (NoticeSeverity::Error, "failed"),
                    PluginServiceState::Unknown => (NoticeSeverity::Warn, "unknown"),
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
                        .with_default_action_hint_for_prefix(prefix)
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
        self.env
            .plugins
            .iter()
            .find(|client| client.manifest().name == name)
            .cloned()
    }

    #[must_use]
    pub fn session_context_snapshot(&self) -> SessionContextSnapshot {
        let session = self.active_session();
        let mut snapshot = SessionContextSnapshot {
            model: session.meta.model.clone(),
            model_display_name: session.meta.model_display_name.clone(),
            provider: session.meta.provider.clone(),
            session_id: session.meta.session_id.clone(),
            context_window: session.usage.context_window,
            latest_context_tokens: session.usage.latest_context_tokens,
            session_input_tokens: session.usage.usage.input_tokens,
            session_cache_read_tokens: session.usage.usage.cache_read_tokens,
            session_cache_write_tokens: session.usage.usage.cache_write_tokens,
            ..session.usage.context_metadata.into()
        };
        accumulate_messages_into_snapshot(
            &session.transcript.messages,
            session.transcript.has_leading_compaction_summary,
            &mut snapshot,
        );
        snapshot
    }

    /// Builds the serialized frontend render context for `viewport`.
    #[must_use]
    pub fn plugin_render_context(&self, viewport: (u16, u16)) -> Option<serde_json::Value> {
        let (body_w, body_h) = crate::render::plugin_render::plugin_view_body_size(viewport);
        serde_json::to_value(crate::render::plugin_render::render_context_from_app(
            self, body_w, body_h,
        ))
        .ok()
    }

    /// Populates `render` with body dimensions, glyphs, and theme palette when `viewport` is
    /// `Some((width, height))`.
    #[must_use]
    pub fn plugin_command_context(&self, viewport: Option<(u16, u16)>) -> PluginCommandContext {
        let render = viewport.and_then(|size| self.plugin_render_context(size));
        let session = self.active_session();
        PluginCommandContext {
            session_id: session.meta.session_id.clone(),
            cwd: session.meta.cwd.as_deref().map(PathBuf::from),
            model: Some(session.meta.model.clone()),
            provider: session.meta.provider.clone(),
            session_context: Some(self.session_context_snapshot()),
            render,
        }
    }
}

fn append_content_blocks(existing: &mut Vec<ContentBlock>, incoming: Vec<ContentBlock>) {
    let mut incoming = incoming.into_iter();
    if let (
        Some(ContentBlock::Text { text: prev, .. }),
        Some(ContentBlock::Text { text: next, .. }),
    ) = (existing.last_mut(), incoming.as_slice().first())
    {
        prev.push_str("\n\n");
        prev.push_str(next);
        _ = incoming.next();
    } else if !existing.is_empty() && !incoming.as_slice().is_empty() {
        existing.push(ContentBlock::Text {
            text: "\n\n".to_owned(),
            citations: Vec::new(),
        });
    }
    existing.extend(incoming);
}

fn summarize_plugin_error(reason: &str) -> String {
    first_line_compact(reason).unwrap_or_else(|| "restart failed".to_owned())
}
