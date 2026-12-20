//! Guard plugin rule summary extraction for the TUI mode policy display.

use std::path::{Path, PathBuf};

use ox_core::plugin::PluginConfig;

use crate::workspace::WorkspaceRuntime;

pub(super) fn collect_guard_rule_summaries(ws: &WorkspaceRuntime) -> Vec<String> {
    collect_guard_rule_summaries_from_plugins(&ws.runtime.extensions.plugins, &ws.workdir)
}

pub(super) fn collect_guard_rule_summaries_from_plugins(
    plugins: &[PluginConfig],
    workdir: &Path,
) -> Vec<String> {
    let mut summaries = Vec::new();
    for plugin in plugins {
        if !plugin.is_enabled() || !is_guard_plugin(plugin) {
            continue;
        }
        let mut explicit_rules = Vec::new();
        let mut file_edits_enabled = false;
        let mut auto_classifier_enabled = false;

        let GuardConfigPaths { configs, overlays } =
            extract_guard_config_paths(&plugin.command, workdir);
        for path in configs {
            extract_guard_rules_from_file(
                &path,
                &mut explicit_rules,
                &mut file_edits_enabled,
                &mut auto_classifier_enabled,
                false,
            );
        }
        extract_guard_rules_from_json(
            &plugin.config,
            &mut explicit_rules,
            &mut file_edits_enabled,
            &mut auto_classifier_enabled,
            false,
        );
        for path in overlays {
            extract_guard_rules_from_file(
                &path,
                &mut explicit_rules,
                &mut file_edits_enabled,
                &mut auto_classifier_enabled,
                true,
            );
        }

        if file_edits_enabled {
            summaries.push("file-edits (PermissionRequest)".to_owned());
        }
        summaries.extend(explicit_rules);
        if auto_classifier_enabled {
            summaries.push("auto-classifier (PermissionRequest)".to_owned());
        }
    }
    summaries
}

fn is_guard_plugin(plugin: &PluginConfig) -> bool {
    if plugin.name == "guard" || plugin.name == "ox-plugin-guard" {
        return true;
    }
    plugin
        .command
        .first()
        .and_then(|bin| Path::new(bin).file_name())
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|name| name == "ox-plugin-guard")
}

#[derive(Default)]
struct GuardConfigPaths {
    configs: Vec<PathBuf>,
    overlays: Vec<PathBuf>,
}

fn extract_guard_config_paths(command: &[String], workdir: &Path) -> GuardConfigPaths {
    let Some(args) = command.get(1..) else {
        return GuardConfigPaths::default();
    };
    let mut result = GuardConfigPaths::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (is_overlay, raw) = if arg == "--config" || arg == "-c" {
            (false, iter.next().map(String::as_str))
        } else if let Some(val) = arg
            .strip_prefix("--config=")
            .or_else(|| arg.strip_prefix("-c="))
        {
            (false, Some(val))
        } else if arg == "--overlay" || arg == "-o" {
            (true, iter.next().map(String::as_str))
        } else if let Some(val) = arg
            .strip_prefix("--overlay=")
            .or_else(|| arg.strip_prefix("-o="))
        {
            (true, Some(val))
        } else {
            (false, None)
        };
        if let Some(raw_path) = raw {
            let path = PathBuf::from(raw_path);
            let resolved = if path.is_relative() {
                workdir.join(path)
            } else {
                path
            };
            if is_overlay {
                result.overlays.push(resolved);
            } else {
                result.configs.push(resolved);
            }
        }
    }
    result
}

fn extract_guard_rules_from_file(
    path: &Path,
    out: &mut Vec<String>,
    file_edits_enabled: &mut bool,
    auto_classifier_enabled: &mut bool,
    is_overlay: bool,
) {
    if let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(table) = raw.parse::<toml::Table>()
        && let Ok(value) = serde_json::to_value(&table)
    {
        extract_guard_rules_from_json(
            &value,
            out,
            file_edits_enabled,
            auto_classifier_enabled,
            is_overlay,
        );
    }
}

fn extract_guard_rules_from_json(
    value: &serde_json::Value,
    out: &mut Vec<String>,
    file_edits_enabled: &mut bool,
    auto_classifier_enabled: &mut bool,
    is_overlay: bool,
) {
    if let Some(entries) = value.get("rules").and_then(serde_json::Value::as_array) {
        for (idx, entry) in entries.iter().enumerate() {
            let Some(rule) = entry.as_object() else {
                continue;
            };
            let label = rule
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map_or_else(|| format!("#{}", idx + 1), str::to_owned);
            let event = rule
                .get("event")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("hook");
            out.push(format!("{label} ({event})"));
        }
    }
    apply_guard_preset_toggle(value, "file_edits", file_edits_enabled, is_overlay);
    apply_guard_preset_toggle(
        value,
        "auto_classifier",
        auto_classifier_enabled,
        is_overlay,
    );
}

fn apply_guard_preset_toggle(
    value: &serde_json::Value,
    section: &str,
    target: &mut bool,
    is_overlay: bool,
) {
    if let Some(enabled) = value
        .get(section)
        .and_then(|table| table.get("enabled"))
        .and_then(serde_json::Value::as_bool)
    {
        *target = if is_overlay {
            *target || enabled
        } else {
            enabled
        };
    }
}
