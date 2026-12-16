//! `/plugin` live status projection into [`InspectorState`].

use std::collections::HashSet;

use crossterm::event::KeyCode;
use ox_core::plugin::PluginClient;
use ox_protocol::plugin::{PluginManifest, PluginServiceState, PluginServiceStatus};

use super::{ActiveOverlay, App, OverlayKind, PluginLoadKind, first_line_compact};
use crate::input::inspector::{InspectorAction, InspectorItem, InspectorState, InspectorStatus};
use crate::input::overlay::Overlay;

fn restart_item_action() -> InspectorAction {
    InspectorAction {
        id: "restart",
        key: KeyCode::Char('r'),
        key_label: "r",
        label: "restart",
        requires_idle: true,
    }
}

pub(super) fn plugin_inspector_global_actions() -> Vec<InspectorAction> {
    vec![
        InspectorAction {
            id: "reload_all",
            key: KeyCode::Char('R'),
            key_label: "R",
            label: "reload all",
            requires_idle: true,
        },
        InspectorAction {
            id: "copy",
            key: KeyCode::Char('c'),
            key_label: "c",
            label: "copy",
            requires_idle: false,
        },
    ]
}

impl App {
    pub(super) fn build_plugin_inspector_state(&self) -> InspectorState {
        let (items, banner) = self.build_plugin_inspector_items();
        InspectorState::new(
            "Plugins",
            "No plugins configured",
            items,
            plugin_inspector_global_actions(),
        )
        .with_banner(banner)
    }

    /// Synchronizes an open `/plugin` inspector overlay with the current plugin, service, and
    /// statusline state.
    pub(crate) fn sync_plugin_inspector(&mut self) {
        let is_plugin_inspector = matches!(
            self.overlay.as_ref(),
            Some(ActiveOverlay {
                overlay: Overlay::Inspector(_),
                kind: OverlayKind::PluginInspector,
            })
        );
        if !is_plugin_inspector {
            return;
        }
        let (items, banner) = self.build_plugin_inspector_items();
        if let Some(ActiveOverlay {
            overlay: Overlay::Inspector(state),
            kind: OverlayKind::PluginInspector,
        }) = self.overlay.as_mut()
        {
            state.update_items(items, banner);
        }
    }

    pub(crate) fn build_plugin_inspector_items(
        &self,
    ) -> (Vec<InspectorItem>, Option<(InspectorStatus, String)>) {
        let banner = self.plugin_load_kind().map(|kind| {
            let label = match kind {
                PluginLoadKind::Startup => "Loading plugins...",
                PluginLoadKind::Reload => "Reloading plugins...",
            };
            (InspectorStatus::Pending, label.to_owned())
        });

        let mut items = Vec::new();
        let mut listed: HashSet<String> = HashSet::new();

        for client in self.plugins() {
            let manifest = client.manifest();
            listed.insert(manifest.name.clone());
            self.push_plugin_client_items(client, &manifest, &mut items);
        }

        for name in self.unavailable_plugins() {
            if listed.insert(name.clone()) {
                let reason = self.unavailable_plugin_reason(name);
                let pending = self.is_reloading_plugin(name);
                let (status, summary) = if pending {
                    (InspectorStatus::Pending, "restarting...".to_owned())
                } else {
                    (InspectorStatus::Error, format_unavailable_detail(reason))
                };
                let details = reason.map_or_else(Vec::new, split_detail_lines);
                items.push(InspectorItem {
                    id: format!("plugin:{name}"),
                    depth: 0,
                    status,
                    name: name.clone(),
                    tag: None,
                    summary,
                    details,
                    actions: vec![restart_item_action()],
                });
            }
        }

        if self.statusline().enabled {
            items.push(self.build_statusline_item());
        }

        (items, banner)
    }

    fn push_plugin_client_items(
        &self,
        client: &PluginClient,
        manifest: &PluginManifest,
        items: &mut Vec<InspectorItem>,
    ) {
        let name = manifest.name.as_str();
        let tag = (!manifest.version.is_empty()).then(|| {
            if manifest.version.starts_with('v') {
                manifest.version.clone()
            } else {
                format!("v{}", manifest.version)
            }
        });
        let auto_restarting = self
            .restarting_plugins()
            .iter()
            .find(|entry| entry.plugin == name);
        let manual_reloading = self.is_reloading_plugin(name);
        let unavailable = client.is_unavailable() || self.unavailable_plugins().contains(name);
        let has_service_issues = manifest
            .services
            .iter()
            .any(|service| service.state != PluginServiceState::Ready);

        let (status, summary, details) = if manual_reloading {
            (
                InspectorStatus::Pending,
                "restarting...".to_owned(),
                Vec::new(),
            )
        } else if let Some(restart) = auto_restarting {
            (
                InspectorStatus::Pending,
                format!(
                    "restarting (attempt {}/{})",
                    restart.attempt, restart.max_attempts
                ),
                Vec::new(),
            )
        } else if unavailable {
            let reason = self
                .unavailable_plugin_reason(name)
                .map(str::to_owned)
                .or_else(|| client.unavailable_reason());
            let summary = format_unavailable_detail(reason.as_deref());
            let details = reason.as_deref().map_or_else(Vec::new, split_detail_lines);
            (InspectorStatus::Error, summary, details)
        } else if has_service_issues {
            (
                InspectorStatus::Warn,
                summarize_plugin_manifest(manifest),
                build_plugin_capability_details(manifest),
            )
        } else {
            (
                InspectorStatus::Ok,
                summarize_plugin_manifest(manifest),
                build_plugin_capability_details(manifest),
            )
        };

        items.push(InspectorItem {
            id: format!("plugin:{name}"),
            depth: 0,
            status,
            name: name.to_owned(),
            tag,
            summary,
            details,
            actions: vec![restart_item_action()],
        });

        if !unavailable {
            for service in &manifest.services {
                items.push(self.build_plugin_service_item(name, service));
            }
        }
    }

    fn build_plugin_service_item(
        &self,
        plugin_name: &str,
        service: &PluginServiceStatus,
    ) -> InspectorItem {
        let pending = self.is_restarting_service(plugin_name, &service.name);
        let (status, summary) = if pending {
            (InspectorStatus::Pending, "restarting...".to_owned())
        } else {
            match service.state {
                PluginServiceState::Ready => (
                    InspectorStatus::Ok,
                    service
                        .summary
                        .as_deref()
                        .and_then(first_line_compact)
                        .unwrap_or_else(|| "ready".to_owned()),
                ),
                PluginServiceState::Degraded => (
                    InspectorStatus::Warn,
                    format_service_detail(service, "degraded"),
                ),
                PluginServiceState::Failed => (
                    InspectorStatus::Error,
                    format_service_detail(service, "failed"),
                ),
            }
        };

        let mut details = Vec::new();
        if let Some(error) = service.error.as_deref() {
            details.extend(split_detail_lines(error));
        }
        if let Some(svc_summary) = service.summary.as_deref()
            && service.error.is_some()
        {
            details.extend(split_detail_lines(svc_summary));
        }

        InspectorItem {
            id: format!("service:{plugin_name}:{}", service.name),
            depth: 1,
            status,
            name: service.name.clone(),
            tag: None,
            summary,
            details,
            actions: vec![restart_item_action()],
        }
    }

    fn build_statusline_item(&self) -> InspectorItem {
        let active = !self.statusline_lines().is_empty();
        let custom = self.statusline().command.is_some();
        let (status, summary) = match (active, custom) {
            (true, false) => (InspectorStatus::Ok, "active"),
            (true, true) => (InspectorStatus::Ok, "custom command"),
            (false, false) => (InspectorStatus::Inactive, "inactive"),
            (false, true) => (InspectorStatus::Inactive, "custom command (inactive)"),
        };
        InspectorItem {
            id: "statusline".to_owned(),
            depth: 0,
            status,
            name: "statusline".to_owned(),
            tag: None,
            summary: summary.to_owned(),
            details: Vec::new(),
            actions: Vec::new(),
        }
    }
}

fn split_detail_lines(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed.lines().map(ToOwned::to_owned).collect()
}

fn summarize_plugin_manifest(manifest: &PluginManifest) -> String {
    let mut parts = Vec::new();
    let count_part = |count: usize, singular: &str, plural: &str| {
        format!("{count} {}", crate::pluralize(count, singular, plural))
    };
    if !manifest.tools.is_empty() {
        parts.push(count_part(manifest.tools.len(), "tool", "tools"));
    }
    if !manifest.commands.is_empty() {
        parts.push(count_part(manifest.commands.len(), "command", "commands"));
    }
    if !manifest.hooks.is_empty() {
        parts.push(count_part(manifest.hooks.len(), "hook", "hooks"));
    }
    if !manifest.prompt_sections.is_empty() {
        parts.push(count_part(
            manifest.prompt_sections.len(),
            "prompt",
            "prompts",
        ));
    }
    if !manifest.attachment_converters.is_empty() {
        parts.push(count_part(
            manifest.attachment_converters.len(),
            "converter",
            "converters",
        ));
    }
    if manifest.compaction {
        parts.push("compaction".to_owned());
    }
    if parts.is_empty() {
        "ready".to_owned()
    } else {
        parts.join(", ")
    }
}

fn build_plugin_capability_details(manifest: &PluginManifest) -> Vec<String> {
    let mut lines = Vec::new();
    if !manifest.tools.is_empty() {
        let names: Vec<&str> = manifest.tools.iter().map(|t| t.name.as_str()).collect();
        lines.push(format!("Tools ({}): {}", names.len(), names.join(", ")));
    }
    if !manifest.commands.is_empty() {
        let names: Vec<String> = manifest
            .commands
            .iter()
            .map(|c| format!("/{}", c.name))
            .collect();
        lines.push(format!("Commands ({}): {}", names.len(), names.join(", ")));
    }
    if !manifest.hooks.is_empty() {
        lines.push(format!(
            "Hooks: {} {}",
            manifest.hooks.len(),
            crate::pluralize(manifest.hooks.len(), "subscription", "subscriptions")
        ));
    }
    if !manifest.prompt_sections.is_empty() {
        let names: Vec<&str> = manifest
            .prompt_sections
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        lines.push(format!("Prompts: {}", names.join(", ")));
    }
    if !manifest.attachment_converters.is_empty() {
        lines.push(format!(
            "Converters: {}",
            manifest.attachment_converters.join(", ")
        ));
    }
    if manifest.compaction {
        lines.push("Compaction: enabled".to_owned());
    }
    let failed = manifest
        .services
        .iter()
        .filter(|s| s.state == PluginServiceState::Failed)
        .count();
    let degraded = manifest
        .services
        .iter()
        .filter(|s| s.state == PluginServiceState::Degraded)
        .count();
    if failed > 0 || degraded > 0 {
        let mut issue_parts = Vec::new();
        if failed > 0 {
            issue_parts.push(format!("{failed} failed"));
        }
        if degraded > 0 {
            issue_parts.push(format!("{degraded} degraded"));
        }
        lines.push(format!("Service issues: {}", issue_parts.join(", ")));
    }
    lines
}

fn format_unavailable_detail(reason: Option<&str>) -> String {
    match reason.and_then(first_line_compact) {
        Some(summary) => format!("unavailable: {summary}"),
        None => "unavailable".to_owned(),
    }
}

fn format_service_detail(service: &PluginServiceStatus, fallback: &str) -> String {
    service
        .error
        .as_deref()
        .or(service.summary.as_deref())
        .and_then(first_line_compact)
        .unwrap_or_else(|| fallback.to_owned())
}
