//! `/plugin` live status projection into [`InspectorState`].

use std::collections::HashSet;

use crossterm::event::KeyCode;
use ox_core::plugin::PluginClient;
use ox_protocol::plugin::{PluginManifest, PluginServiceState, PluginServiceStatus};

use super::{App, OverlayKind, PluginLoadKind, first_line_compact};
use crate::input::inspector::{
    InspectorAction, InspectorActionKind, InspectorItem, InspectorState, InspectorStatus,
};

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
        self.sync_inspector(
            |kind| matches!(kind, OverlayKind::PluginInspector),
            Self::build_plugin_inspector_items,
        );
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

        for (name, reason) in self.unavailable_plugins() {
            if listed.insert(name.clone()) {
                let reason = reason.as_deref();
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
                    actions: vec![restart_plugin_action(name.clone())],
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
        let unavailable = self.is_client_unavailable(client);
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
            let reason = self.plugin_unavailable_reason(client);
            let summary = format_unavailable_detail(reason.as_deref());
            let details = reason.as_deref().map_or_else(Vec::new, split_detail_lines);
            (InspectorStatus::Error, summary, details)
        } else if has_service_issues {
            (
                InspectorStatus::Warn,
                summarize_plugin_manifest(manifest),
                build_plugin_capability_details(manifest, self.command_prefix()),
            )
        } else {
            (
                InspectorStatus::Ok,
                summarize_plugin_manifest(manifest),
                build_plugin_capability_details(manifest, self.command_prefix()),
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
            actions: vec![restart_plugin_action(name.to_owned())],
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
                PluginServiceState::AuthRequired => (
                    InspectorStatus::Warn,
                    format_service_detail(service, "auth required"),
                ),
                PluginServiceState::Degraded => (
                    InspectorStatus::Warn,
                    format_service_detail(service, "degraded"),
                ),
                PluginServiceState::Failed => (
                    InspectorStatus::Error,
                    format_service_detail(service, "failed"),
                ),
                PluginServiceState::Unknown => (
                    InspectorStatus::Warn,
                    format_service_detail(service, "unknown"),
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
            actions: vec![restart_service_action(
                plugin_name.to_owned(),
                service.name.clone(),
            )],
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

fn plugin_inspector_global_actions() -> Vec<InspectorAction> {
    vec![
        InspectorAction {
            kind: InspectorActionKind::ReloadAllPlugins,
            key: KeyCode::Char('R'),
            key_label: "R",
            label: "reload all",
        },
        InspectorAction {
            kind: InspectorActionKind::CopySelected,
            key: KeyCode::Char('c'),
            key_label: "c",
            label: "copy",
        },
    ]
}

fn restart_plugin_action(plugin: String) -> InspectorAction {
    InspectorAction {
        kind: InspectorActionKind::ReloadPlugin(plugin),
        key: KeyCode::Char('r'),
        key_label: "r",
        label: "restart",
    }
}

fn restart_service_action(plugin: String, service: String) -> InspectorAction {
    InspectorAction {
        kind: InspectorActionKind::RestartPluginService { plugin, service },
        key: KeyCode::Char('r'),
        key_label: "r",
        label: "restart",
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

fn build_plugin_capability_details(manifest: &PluginManifest, command_prefix: char) -> Vec<String> {
    let mut lines = Vec::new();
    if !manifest.tools.is_empty() {
        let names: Vec<&str> = manifest.tools.iter().map(|t| t.name.as_str()).collect();
        lines.push(format!("Tools ({}): {}", names.len(), names.join(", ")));
    }
    if !manifest.commands.is_empty() {
        let names: Vec<String> = manifest
            .commands
            .iter()
            .map(|c| format!("{command_prefix}{}", c.name))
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
    let auth_required = manifest
        .services
        .iter()
        .filter(|s| s.state == PluginServiceState::AuthRequired)
        .count();
    let degraded = manifest
        .services
        .iter()
        .filter(|s| s.state == PluginServiceState::Degraded)
        .count();
    let unknown = manifest
        .services
        .iter()
        .filter(|s| s.state == PluginServiceState::Unknown)
        .count();
    if failed > 0 || auth_required > 0 || degraded > 0 || unknown > 0 {
        let mut issue_parts = Vec::new();
        if failed > 0 {
            issue_parts.push(format!("{failed} failed"));
        }
        if auth_required > 0 {
            issue_parts.push(format!("{auth_required} auth required"));
        }
        if degraded > 0 {
            issue_parts.push(format!("{degraded} degraded"));
        }
        if unknown > 0 {
            issue_parts.push(format!("{unknown} unknown"));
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ox_core::plugin::{PluginLifecycleEvent, ToolDefinition};
    use ox_core::test_support::{ScriptedPlugin, TEST_MODEL};
    use ox_protocol::plugin::{
        HookErrorPolicy, HookEvent, PluginCommand, PluginHookSubscription, PluginManifest,
        PluginServiceState, PluginServiceStatus, PromptSection,
    };
    use serde_json::json;

    use super::*;
    use crate::render::statusline::{StatusLineConfig, parse_ansi_lines};

    fn rich_manifest() -> PluginManifest {
        PluginManifest {
            tools: vec![ToolDefinition {
                name: "search".into(),
                description: "Search".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                parallel_safe: false,
                backgroundable: false,
                subagent_only: false,
                display_arg: None,
            }],
            commands: vec![PluginCommand {
                name: "stats".into(),
                description: "Show stats".into(),
                default_keybinding: None,
                arguments: Vec::new(),
                inline_trigger: None,
            }],
            hooks: vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
            prompt_sections: vec![PromptSection::new("guide", "rules")],
            attachment_converters: vec!["application/pdf".into()],
            compaction: true,
            services: vec![
                PluginServiceStatus {
                    name: "primary".into(),
                    state: PluginServiceState::Ready,
                    summary: None,
                    error: None,
                },
                PluginServiceStatus {
                    name: "search".into(),
                    state: PluginServiceState::Degraded,
                    summary: Some("2 tools".into()),
                    error: Some("high latency\nretry soon".into()),
                },
                PluginServiceStatus {
                    name: "auth".into(),
                    state: PluginServiceState::Failed,
                    summary: None,
                    error: None,
                },
                PluginServiceStatus {
                    name: "oauth_srv".into(),
                    state: PluginServiceState::AuthRequired,
                    summary: None,
                    error: Some("Authentication required. Run /mcp auth oauth_srv.".into()),
                },
                PluginServiceStatus {
                    name: "future_srv".into(),
                    state: PluginServiceState::Unknown,
                    summary: None,
                    error: None,
                },
            ],
            ..PluginManifest::new("suite", "v2.0.0")
        }
    }

    #[tokio::test]
    async fn build_plugin_inspector_items_projects_capabilities_states_and_statusline() {
        let client = Arc::new(
            ScriptedPlugin::new(rich_manifest())
                .connect()
                .await
                .expect("connect scripted plugin"),
        );
        let mut app = App::new(TEST_MODEL).with_plugins(vec![client]);
        app.begin_plugin_load(PluginLoadKind::Startup);
        app.mark_plugin_unavailable_with_reason("offline", "spawn failed\nmissing binary");
        app.begin_single_plugin_reload("offline".into());
        app.begin_service_restart("suite".into(), "auth".into());

        let (items, banner) = app.build_plugin_inspector_items();
        assert_eq!(
            banner,
            Some((InspectorStatus::Pending, "Loading plugins...".into()))
        );

        let suite = items
            .iter()
            .find(|i| i.id == "plugin:suite")
            .expect("suite");
        assert_eq!(suite.status, InspectorStatus::Warn);
        assert_eq!(suite.tag.as_deref(), Some("v2.0.0"));
        assert_eq!(
            suite.summary,
            "1 tool, 1 command, 1 hook, 1 prompt, 1 converter, compaction"
        );
        assert!(suite.details.iter().any(|l| l == "Tools (1): search"));
        assert!(suite.details.iter().any(|l| l == "Commands (1): /stats"));
        assert!(suite.details.iter().any(|l| l == "Hooks: 1 subscription"));
        assert!(suite.details.iter().any(|l| l == "Prompts: guide"));
        assert!(
            suite
                .details
                .iter()
                .any(|l| l == "Converters: application/pdf")
        );
        assert!(suite.details.iter().any(|l| l == "Compaction: enabled"));
        assert!(
            suite.details.iter().any(|l| {
                l == "Service issues: 1 failed, 1 auth required, 1 degraded, 1 unknown"
            })
        );

        let future_srv = items
            .iter()
            .find(|i| i.id == "service:suite:future_srv")
            .expect("future_srv");
        assert_eq!(future_srv.status, InspectorStatus::Warn);
        assert_eq!(future_srv.summary, "unknown");

        let oauth_srv = items
            .iter()
            .find(|i| i.id == "service:suite:oauth_srv")
            .expect("oauth_srv");
        assert_eq!(oauth_srv.status, InspectorStatus::Warn);
        assert_eq!(
            oauth_srv.summary,
            "Authentication required. Run /mcp auth oauth_srv."
        );

        let primary = items
            .iter()
            .find(|i| i.id == "service:suite:primary")
            .expect("primary");
        assert_eq!(primary.summary, "ready");

        let degraded = items
            .iter()
            .find(|i| i.id == "service:suite:search")
            .expect("degraded");
        assert_eq!(degraded.status, InspectorStatus::Warn);
        assert_eq!(
            degraded.details,
            vec!["high latency", "retry soon", "2 tools"]
        );

        let restarting_svc = items
            .iter()
            .find(|i| i.id == "service:suite:auth")
            .expect("restarting auth");
        assert_eq!(restarting_svc.status, InspectorStatus::Pending);
        assert_eq!(restarting_svc.summary, "restarting...");

        let offline = items
            .iter()
            .find(|i| i.id == "plugin:offline")
            .expect("offline");
        assert_eq!(offline.status, InspectorStatus::Pending);
        assert_eq!(offline.details, vec!["spawn failed", "missing binary"]);

        app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Restarting {
            plugin: "suite".into(),
            attempt: 2,
            max_attempts: 3,
        });
        let (restarting_items, _) = app.build_plugin_inspector_items();
        let suite_restarting = restarting_items
            .iter()
            .find(|i| i.id == "plugin:suite")
            .expect("suite restarting");
        assert_eq!(suite_restarting.status, InspectorStatus::Pending);
        assert_eq!(suite_restarting.summary, "restarting (attempt 2/3)");
    }

    #[test]
    fn build_plugin_inspector_items_projects_statusline_states() {
        for (command, lines, expected_status, expected_summary) in [
            (None, Vec::new(), InspectorStatus::Inactive, "inactive"),
            (
                Some(vec!["echo".into()]),
                Vec::new(),
                InspectorStatus::Inactive,
                "custom command (inactive)",
            ),
            (
                Some(vec!["echo".into()]),
                parse_ansi_lines(["ok"]),
                InspectorStatus::Ok,
                "custom command",
            ),
        ] {
            let mut sl_app = App::new(TEST_MODEL).with_statusline(StatusLineConfig {
                enabled: true,
                command,
                ..StatusLineConfig::default()
            });
            sl_app.set_statusline_lines(lines);
            let (sl_items, _) = sl_app.build_plugin_inspector_items();
            let row = sl_items
                .iter()
                .find(|i| i.id == "statusline")
                .expect("statusline row");
            assert_eq!(row.status, expected_status);
            assert_eq!(row.summary, expected_summary);
        }
    }
}
