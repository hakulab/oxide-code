//! `/models` slash command parsing, catalog browsing, sync, and info rendering.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use ox_jsonrpc::RpcError;
use ox_protocol::plugin::{
    CommandInvokeParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode,
};

use crate::cache::{SyncOutcome, build_http_client, models_cache_path, sync_catalog};
use crate::config::CatalogPluginConfig;
use crate::normalize::{NormalizedModel, load_merged_layers, lookup_model};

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
        arguments: vec![PluginCommandArg {
            name: "action".to_owned(),
            description: Some("[list [filter] | sync [--force] | info <id>]".to_owned()),
            required: false,
        }],
    }
}

pub(crate) fn parse_models_args(raw: &str) -> std::result::Result<ModelsSubcommand, String> {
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
) -> std::result::Result<PluginCommandOutput, RpcError> {
    let subcommand = parse_models_args(&invoke.args).map_err(RpcError::invalid_params)?;
    let trusted_cwd = (invoke.trusted == Some(true))
        .then_some(invoke.context.cwd.as_deref())
        .flatten();

    match subcommand {
        ModelsSubcommand::List { filter } => {
            let (models, cache_exists) = load_layers_for_context(config, trusted_cwd)?;
            let content = render_models_list(&models, filter.as_deref(), cache_exists);
            Ok(PluginCommandOutput {
                content,
                description: Some("Model catalog".to_owned()),
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
            })
        }

        ModelsSubcommand::Sync { force } => {
            let client = build_http_client(config)
                .map_err(|err| RpcError::internal_error(format!("{err:#}")))?;
            let outcome = sync_catalog(config, &client, force)
                .await
                .map_err(|err| RpcError::internal_error(format!("catalog sync failed: {err:#}")))?;
            let content = render_sync_outcome(&outcome);
            Ok(PluginCommandOutput {
                content,
                description: Some("Model catalog sync".to_owned()),
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
            })
        }

        ModelsSubcommand::Info { id } => {
            let (models, cache_exists) = load_layers_for_context(config, trusted_cwd)?;
            let content = match lookup_model(&models, &id) {
                Some(model) => render_model_info(model),
                None => render_model_not_found(&id, cache_exists),
            };
            Ok(PluginCommandOutput {
                content,
                description: Some(format!("Model info: {id}")),
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
            })
        }
    }
}

fn load_layers_for_context(
    config: &CatalogPluginConfig,
    trusted_cwd: Option<&Path>,
) -> std::result::Result<(std::collections::BTreeMap<String, NormalizedModel>, bool), RpcError> {
    let cache_path = config
        .resolve_cache_dir()
        .map(|dir| models_cache_path(&dir));
    let cache_exists = cache_path.as_deref().is_some_and(Path::is_file);
    let user_path = user_catalog_path();
    let project_path = trusted_cwd.map(|cwd| cwd.join(".ox").join("models.toml"));

    let models = load_merged_layers(
        cache_path.as_deref(),
        user_path.as_deref(),
        project_path.as_deref(),
    )
    .map_err(|err| {
        RpcError::internal_error(format!("failed to load model catalog layers: {err:#}"))
    })?;

    Ok((models, cache_exists))
}

fn user_catalog_path() -> Option<PathBuf> {
    ox_sys::xdg::config_home().map(|dir| dir.join("ox").join("models.toml"))
}

fn render_models_list(
    models: &std::collections::BTreeMap<String, NormalizedModel>,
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
        if !cache_exists {
            out.push_str("\nSynced catalog cache not found. Run `/models sync` to populate it.\n");
        }
        return out;
    }

    let mut out = String::new();
    out.push_str("| ID | Name | Wire | Context | Max Output | Reasoning | Pricing (in/out) |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");

    for model in matched.iter().take(MAX_LIST_ROWS) {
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
            "| `{}` | {} | {} | {} | {} | {} | {} |",
            model.id,
            escape_md_cell(model.display_name()),
            model.wire.as_str(),
            format_tokens(model.context_window),
            format_tokens(model.max_output_tokens),
            reasoning,
            pricing
        );
    }

    if matched.len() > MAX_LIST_ROWS {
        let total = matched.len();
        _ = writeln!(
            out,
            "\nShowing {MAX_LIST_ROWS} of {total} models. Pass a filter to narrow results, for example `/models list <query>`."
        );
    }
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
            _ = writeln!(
                out,
                "Model catalog cache is fresh ({model_count} models, last synced at `{last_synced_at}`)."
            );
            _ = writeln!(out, "\nCache: `{}`", cache_path.display());
            out.push_str("\nRun `/models sync --force` to bypass TTL and refresh now.\n");
        }

        SyncOutcome::NotModified {
            cache_path,
            model_count,
            warnings,
        } => {
            _ = writeln!(
                out,
                "Model catalog is up to date (HTTP 304 Not Modified, {model_count} models)."
            );
            _ = writeln!(out, "\nCache: `{}`", cache_path.display());
            append_warnings(&mut out, warnings);
        }

        SyncOutcome::Updated {
            cache_path,
            model_count,
            sources,
            warnings,
        } => {
            let source_list = sources.join(", ");
            _ = writeln!(out, "Synced {model_count} model(s) from {source_list}.");
            _ = writeln!(out, "\nCache: `{}`", cache_path.display());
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

fn render_model_info(model: &NormalizedModel) -> String {
    let mut out = String::new();
    _ = writeln!(out, "### `{}`\n", model.id);
    _ = writeln!(out, "- **Name**: {}", model.display_name());
    _ = writeln!(out, "- **Provider wire**: `{}`", model.wire.as_str());
    _ = writeln!(out, "- **Context window**: {} tokens", model.context_window);
    _ = writeln!(
        out,
        "- **Max output tokens**: {} tokens",
        model.max_output_tokens
    );
    _ = writeln!(
        out,
        "- **Supports reasoning**: {}",
        if model.supports_reasoning {
            "yes"
        } else {
            "no"
        }
    );
    if !model.supported_efforts.is_empty() {
        _ = writeln!(
            out,
            "- **Supported efforts**: {}",
            model.supported_efforts.join(", ")
        );
    }
    _ = writeln!(
        out,
        "- **Input modalities**: {}",
        model.input_modalities.join(", ")
    );
    if let Some(bytes) = model.max_attachment_bytes {
        _ = writeln!(out, "- **Max attachment bytes**: {bytes}");
    }
    if let Some(pricing) = model.pricing {
        _ = writeln!(
            out,
            "- **Pricing (USD per 1M tokens)**: input ${:.4}, output ${:.4}, cache read ${:.4}, cache write ${:.4}",
            pricing.input, pricing.output, pricing.cache_read, pricing.cache_write
        );
    } else {
        out.push_str("- **Pricing**: not configured\n");
    }
    out
}

fn render_model_not_found(id: &str, cache_exists: bool) -> String {
    let mut out = format!("Model `{id}` was not found in synced, user, or project catalogs.\n");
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
    use std::collections::BTreeMap;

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
                    input_modalities: vec!["text".to_owned()],
                    max_attachment_bytes: None,
                    pricing: None,
                },
            );
        }

        let rendered = render_models_list(&models, None, true);
        assert!(rendered.contains("Showing 50 of 60 models"));
        assert!(rendered.contains("acme-model-49"));
        assert!(!rendered.contains("acme-model-50"));
    }
}
