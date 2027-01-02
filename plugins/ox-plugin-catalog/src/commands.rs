//! `/models` slash command parsing, catalog browsing, sync, and info rendering.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::result::Result;
use std::sync::Arc;

use ox_jsonrpc::RpcError;
use ox_protocol::plugin::{
    CommandInvokeParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode,
};
use tokio::sync::Mutex;

use crate::cache::{SyncOutcome, build_http_client, models_cache_path, sync_catalog};
use crate::config::{CatalogPluginConfig, default_cache_dir};
use crate::normalize::{
    LoadedCatalogLayers, NormalizedModel, load_merged_layers, lookup_model, modality_label,
};

const MAX_LIST_ROWS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelsSubcommand {
    List { filter: Option<String> },
    Sync { force: bool },
    Info { id: String },
}

pub(crate) fn models_command() -> PluginCommand {
    PluginCommand {
        name: "models".to_owned(),
        description: "Browse, inspect, and sync the model catalog".to_owned(),
        default_keybinding: None,
        inline_trigger: None,
        arguments: vec![PluginCommandArg {
            name: "action".to_owned(),
            description: Some("[list [filter] | sync [--force] | info <id>]".to_owned()),
            required: false,
        }],
    }
}

pub(crate) fn parse_models_args(raw: &str) -> Result<ModelsSubcommand, String> {
    let mut tokens = raw.split_whitespace();
    let Some(first) = tokens.next() else {
        return Ok(ModelsSubcommand::List { filter: None });
    };

    if first.eq_ignore_ascii_case("list") {
        let rest: Vec<&str> = tokens.collect();
        let filter = (!rest.is_empty()).then(|| rest.join(" "));
        return Ok(ModelsSubcommand::List { filter });
    }

    if first.eq_ignore_ascii_case("sync") {
        let mut force = false;
        for token in tokens {
            if token.eq_ignore_ascii_case("--force") {
                force = true;
            } else {
                return Err(format!(
                    "unexpected argument `{token}` for `/models sync` (expected optional `--force`)"
                ));
            }
        }
        return Ok(ModelsSubcommand::Sync { force });
    }

    if first.eq_ignore_ascii_case("info") {
        let Some(id) = tokens.next() else {
            return Err(
                "`/models info` requires a model ID (for example: `/models info <id>`)".to_owned(),
            );
        };
        if let Some(extra) = tokens.next() {
            return Err(format!(
                "unexpected extra argument `{extra}` for `/models info <id>`"
            ));
        }
        return Ok(ModelsSubcommand::Info { id: id.to_owned() });
    }

    Err(format!(
        "unknown `/models` subcommand `{first}`: expected `list [filter]`, `sync [--force]`, or `info <id>`"
    ))
}

pub(crate) async fn handle_models_command(
    invoke: &CommandInvokeParams,
    config: &CatalogPluginConfig,
    cache_dir_override: Option<&Path>,
    user_catalog_override: Option<&Path>,
    sync_lock: &Arc<Mutex<()>>,
) -> Result<PluginCommandOutput, RpcError> {
    let subcommand = parse_models_args(&invoke.args).map_err(RpcError::invalid_params)?;
    let trusted_cwd = (invoke.trusted == Some(true))
        .then_some(invoke.context.cwd.as_deref())
        .flatten();

    match subcommand {
        ModelsSubcommand::List { filter } => {
            let (loaded, cache_exists) =
                load_layers_for_context(cache_dir_override, user_catalog_override, trusted_cwd)?;
            let content = render_models_list(
                &loaded.models,
                &loaded.skipped_overrides,
                filter.as_deref(),
                cache_exists,
            );
            Ok(PluginCommandOutput {
                content,
                description: Some("Model catalog".to_owned()),
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            })
        }

        ModelsSubcommand::Sync { force } => {
            let _guard = sync_lock.lock().await;
            let client = build_http_client(config)
                .map_err(|err| RpcError::internal_error(format!("{err:#}")))?;
            let outcome = sync_catalog(config, &client, cache_dir_override, force)
                .await
                .map_err(|err| RpcError::internal_error(format!("catalog sync failed: {err:#}")))?;
            let content = render_sync_outcome(&outcome);
            Ok(PluginCommandOutput {
                content,
                description: Some("Model catalog sync".to_owned()),
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            })
        }

        ModelsSubcommand::Info { id } => {
            let (loaded, cache_exists) =
                load_layers_for_context(cache_dir_override, user_catalog_override, trusted_cwd)?;
            let content = match lookup_model(&loaded.models, &id) {
                Some(model) => render_model_info(model),
                None => render_model_not_found(&id, &loaded.skipped_overrides, cache_exists),
            };
            Ok(PluginCommandOutput {
                content,
                description: Some(format!("Model info: {id}")),
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            })
        }
    }
}

fn load_layers_for_context(
    cache_dir_override: Option<&Path>,
    user_catalog_override: Option<&Path>,
    trusted_cwd: Option<&Path>,
) -> Result<(LoadedCatalogLayers, bool), RpcError> {
    let cache_dir = cache_dir_override
        .map(Path::to_path_buf)
        .or_else(default_cache_dir);
    let cache_path = cache_dir.as_deref().map(models_cache_path);
    let cache_exists = cache_path.as_deref().is_some_and(Path::is_file);
    let user_path = user_catalog_override
        .map(Path::to_path_buf)
        .or_else(user_catalog_path);
    let project_path = trusted_cwd.map(|cwd| cwd.join(".ox").join("models.toml"));

    let loaded = load_merged_layers(
        cache_path.as_deref(),
        user_path.as_deref(),
        project_path.as_deref(),
    )
    .map_err(|err| {
        RpcError::internal_error(format!("failed to load model catalog layers: {err:#}"))
    })?;

    Ok((loaded, cache_exists))
}

fn user_catalog_path() -> Option<PathBuf> {
    ox_sys::xdg::config_home().map(|dir| dir.join("ox").join("models.toml"))
}

fn render_models_list(
    models: &BTreeMap<String, NormalizedModel>,
    skipped_overrides: &[String],
    filter: Option<&str>,
    cache_exists: bool,
) -> String {
    let needle = filter.map(str::to_ascii_lowercase);
    let matched: Vec<&NormalizedModel> = models
        .values()
        .filter(|model| match needle.as_deref() {
            Some(q) => {
                model.id.to_ascii_lowercase().contains(q)
                    || model.display_name().to_ascii_lowercase().contains(q)
                    || model.wire.as_str().contains(q)
            }
            None => true,
        })
        .collect();

    if matched.is_empty() {
        let mut out = match filter {
            Some(q) => format!("No models matched `{q}`.\n"),
            None => "No models found in synced cache, user, or project catalogs.\n".to_owned(),
        };
        append_skipped_overrides_note(&mut out, skipped_overrides);
        if !cache_exists {
            out.push_str("\nSynced catalog cache not found. Run `/models sync` to populate it.\n");
        }
        return out;
    }

    let mut out = String::new();
    out.push_str("| ID | Name | Wire | Context | Max Output | Reasoning | Pricing (in/out) |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");

    for model in matched.iter().take(MAX_LIST_ROWS) {
        let id = &model.id;
        let name = escape_md_cell(model.display_name());
        let wire = model.wire.as_str();
        let context = format_tokens(model.context_window);
        let max_output = format_tokens(model.max_output_tokens);
        let reasoning = if model.supports_reasoning {
            "yes"
        } else {
            "no"
        };
        let pricing = model.pricing.map_or_else(
            || "-".to_owned(),
            |p| format!("${:.2} / ${:.2}", p.input, p.output),
        );
        _ = writeln!(
            out,
            "| `{id}` | {name} | {wire} | {context} | {max_output} | {reasoning} | {pricing} |"
        );
    }

    if matched.len() > MAX_LIST_ROWS {
        let total = matched.len();
        _ = writeln!(
            out,
            "\nShowing {MAX_LIST_ROWS} of {total} models. Pass a filter to narrow results, for example `/models list <query>`."
        );
    }
    append_skipped_overrides_note(&mut out, skipped_overrides);
    if !cache_exists {
        out.push_str("\nSynced catalog cache not found. Run `/models sync` to populate it.\n");
    }

    out
}

fn render_sync_outcome(outcome: &SyncOutcome) -> String {
    let mut out = String::new();
    match outcome {
        SyncOutcome::Fresh {
            cache_path,
            model_count,
            last_synced_at,
        } => {
            let path = cache_path.display();
            _ = writeln!(
                out,
                "Model catalog cache is fresh ({model_count} models, last synced at `{last_synced_at}`)."
            );
            _ = writeln!(out, "\nCache: `{path}`");
            out.push_str("\nRun `/models sync --force` to bypass TTL and refresh now.\n");
        }

        SyncOutcome::NotModified {
            cache_path,
            model_count,
            warnings,
        } => {
            let path = cache_path.display();
            _ = writeln!(
                out,
                "Model catalog is up to date (HTTP 304 Not Modified, {model_count} models)."
            );
            _ = writeln!(out, "\nCache: `{path}`");
            append_warnings(&mut out, warnings);
        }

        SyncOutcome::Updated {
            cache_path,
            model_count,
            sources,
            warnings,
        } => {
            let source_list = sources.join(", ");
            let path = cache_path.display();
            _ = writeln!(out, "Synced {model_count} model(s) from {source_list}.");
            _ = writeln!(out, "\nCache: `{path}`");
            append_warnings(&mut out, warnings);
        }
    }
    out
}

fn append_warnings(out: &mut String, warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    out.push_str("\nWarnings:\n");
    for warning in warnings {
        _ = writeln!(out, "- {warning}");
    }
}

fn append_skipped_overrides_note(out: &mut String, skipped_overrides: &[String]) {
    if skipped_overrides.is_empty() {
        return;
    }
    let count = skipped_overrides.len();
    let sample = skipped_overrides
        .iter()
        .take(5)
        .map(|id| format!("`{id}`"))
        .collect::<Vec<_>>()
        .join(", ");
    _ = writeln!(
        out,
        "\nNote: skipped {count} partial override(s) whose base model is not in the synced cache ({sample}). Run `/models sync` to resolve them."
    );
}

fn render_model_info(model: &NormalizedModel) -> String {
    let mut out = String::new();
    let id = &model.id;
    let name = model.display_name();
    let wire = model.wire.as_str();
    let context_window = model.context_window;
    let max_output_tokens = model.max_output_tokens;
    let reasoning = if model.supports_reasoning {
        "yes"
    } else {
        "no"
    };
    let modalities = model
        .effective_modalities()
        .iter()
        .copied()
        .map(modality_label)
        .collect::<Vec<_>>()
        .join(", ");

    _ = writeln!(out, "### `{id}`\n");
    _ = writeln!(out, "- **Name**: {name}");
    _ = writeln!(out, "- **Provider wire**: `{wire}`");
    _ = writeln!(out, "- **Context window**: {context_window} tokens");
    _ = writeln!(out, "- **Max output tokens**: {max_output_tokens} tokens");
    _ = writeln!(out, "- **Supports reasoning**: {reasoning}");
    if !model.supported_efforts.is_empty() {
        let efforts = model.supported_efforts.join(", ");
        _ = writeln!(out, "- **Supported efforts**: {efforts}");
    }
    _ = writeln!(out, "- **Input modalities**: {modalities}");
    if let Some(bytes) = model.max_attachment_bytes {
        _ = writeln!(out, "- **Max attachment bytes**: {bytes}");
    }
    if let Some(pricing) = model.pricing {
        let input = pricing.input;
        let output = pricing.output;
        let cache_read = pricing.cache_read;
        let cache_write = pricing.cache_write;
        _ = writeln!(
            out,
            "- **Pricing (USD per 1M tokens)**: input ${input:.4}, output ${output:.4}, cache read ${cache_read:.4}, cache write ${cache_write:.4}"
        );
    } else {
        out.push_str("- **Pricing**: not configured\n");
    }
    out
}

fn render_model_not_found(id: &str, skipped_overrides: &[String], cache_exists: bool) -> String {
    let mut out = format!("Model `{id}` was not found in synced, user, or project catalogs.\n");
    append_skipped_overrides_note(&mut out, skipped_overrides);
    if !cache_exists {
        out.push_str("\nSynced catalog cache not found. Run `/models sync` to populate it.\n");
    }
    out
}

fn format_tokens(count: u32) -> String {
    if count >= 1_000_000 && count.is_multiple_of(1_000_000) {
        format!("{}M", count / 1_000_000)
    } else if count >= 1_000 && count.is_multiple_of(1_000) {
        format!("{}k", count / 1_000)
    } else {
        count.to_string()
    }
}

fn escape_md_cell(raw: &str) -> String {
    raw.replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ox_protocol::plugin::{CommandInvokeParams, InputModality, PluginCommandContext};

    use super::*;
    use crate::config::WireKind;

    #[test]
    fn parse_models_args_covers_subcommands_and_rejects_invalid_input() {
        assert_eq!(
            parse_models_args("").unwrap(),
            ModelsSubcommand::List { filter: None }
        );
        assert_eq!(
            parse_models_args("list acme").unwrap(),
            ModelsSubcommand::List {
                filter: Some("acme".to_owned())
            }
        );
        assert_eq!(
            parse_models_args("sync").unwrap(),
            ModelsSubcommand::Sync { force: false }
        );
        assert_eq!(
            parse_models_args("sync --force").unwrap(),
            ModelsSubcommand::Sync { force: true }
        );
        assert_eq!(
            parse_models_args("info acme-pro-1").unwrap(),
            ModelsSubcommand::Info {
                id: "acme-pro-1".to_owned()
            }
        );
        assert!(parse_models_args("info").is_err());
        assert!(parse_models_args("sync --bogus").is_err());
        assert!(parse_models_args("unknown").is_err());
    }

    #[test]
    fn render_models_list_caps_at_50_rows_with_overflow_hint() {
        let mut models = BTreeMap::new();
        for idx in 0..60 {
            let id = format!("acme-model-{idx:02}");
            models.insert(
                id.clone(),
                NormalizedModel {
                    id,
                    name: None,
                    wire: WireKind::OpenAi,
                    context_window: 128_000,
                    max_output_tokens: 16_384,
                    supports_reasoning: false,
                    supported_efforts: Vec::new(),
                    input_modalities: vec![InputModality::Text],
                    max_attachment_bytes: None,
                    pricing: None,
                },
            );
        }

        let rendered = render_models_list(&models, &[], None, true);
        assert!(rendered.contains("Showing 50 of 60 models"));
        assert!(rendered.contains("acme-model-49"));
        assert!(!rendered.contains("acme-model-50"));
    }

    #[tokio::test]
    async fn models_list_and_info_gate_project_catalog_on_trust_and_note_skipped_overrides() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache_dir = dir.path().join("cache");
        let user_path = dir.path().join("user-models.toml");
        let project_dir = dir.path().join("project");
        let ox_dir = project_dir.join(".ox");
        std::fs::create_dir_all(&ox_dir).unwrap();

        std::fs::write(
            &user_path,
            indoc! {r#"
                [[models]]
                id = "orphan-user-alias"
                extends = "unsynced-base"
                context_window = 64000
            "#},
        )
        .unwrap();
        std::fs::write(
            ox_dir.join("models.toml"),
            indoc! {r#"
                [[models]]
                id = "project-only-model"
                name = "Project Only"
                provider_wire = "openai"
                context_window = 128000
                max_output_tokens = 16384
            "#},
        )
        .unwrap();

        let cfg = CatalogPluginConfig::default();
        let sync_lock = Arc::new(Mutex::new(()));

        let untrusted_invoke = CommandInvokeParams {
            name: "models".to_owned(),
            args: "list".to_owned(),
            context: PluginCommandContext {
                cwd: Some(project_dir.clone()),
                ..PluginCommandContext::default()
            },
            trusted: Some(false),
        };
        let untrusted_out = handle_models_command(
            &untrusted_invoke,
            &cfg,
            Some(&cache_dir),
            Some(&user_path),
            &sync_lock,
        )
        .await
        .unwrap();
        assert!(!untrusted_out.content.contains("project-only-model"));
        assert!(untrusted_out.content.contains("orphan-user-alias"));

        let trusted_invoke = CommandInvokeParams {
            trusted: Some(true),
            ..untrusted_invoke
        };
        let trusted_out = handle_models_command(
            &trusted_invoke,
            &cfg,
            Some(&cache_dir),
            Some(&user_path),
            &sync_lock,
        )
        .await
        .unwrap();
        assert!(trusted_out.content.contains("project-only-model"));
        assert!(trusted_out.content.contains("orphan-user-alias"));

        let info_invoke = CommandInvokeParams {
            name: "models".to_owned(),
            args: "info project-only-model".to_owned(),
            context: PluginCommandContext {
                cwd: Some(project_dir),
                ..PluginCommandContext::default()
            },
            trusted: Some(true),
        };
        let info_out = handle_models_command(
            &info_invoke,
            &cfg,
            Some(&cache_dir),
            Some(&user_path),
            &sync_lock,
        )
        .await
        .unwrap();
        assert!(info_out.content.contains("Project Only"));
    }
}
