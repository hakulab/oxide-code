//! CLI entry point for `oxide-code`.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use futures_util::StreamExt as _;

use ox_core::client::google::GoogleWire;
use ox_core::client::openai::OpenAiWire;
use ox_core::client::{Request, ResponseEvent, Wire};
use ox_core::config::{Config, ProviderConfig, ProviderWire};
use ox_core::message::Message;

/// Terminal-based AI coding assistant.
#[derive(Debug, Parser)]
#[command(name = "ox", version, about)]
struct Cli {
    /// Optional subcommand.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Send a single prompt to a configured provider and stream the response.
    Complete {
        /// Prompt text to send to the model.
        #[arg(short, long)]
        prompt: String,
        /// Path to a TOML configuration file.
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Model name or key in the configuration file.
        #[arg(short, long)]
        model: Option<String>,
        /// Optional system instruction.
        #[arg(short, long)]
        system: Option<String>,
        /// Optional base URL override for the provider.
        #[arg(long)]
        base_url: Option<String>,
        /// Optional API key (prefer environment variable `GEMINI_API_KEY` or config file).
        #[arg(long, env = "GEMINI_API_KEY")]
        api_key: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::Complete {
            prompt,
            config,
            model,
            system,
            base_url,
            api_key,
        }) => {
            let (provider_cfg, wire_model, max_output_tokens) =
                resolve_provider(config, model.as_deref(), base_url, api_key).await?;

            let wire: Box<dyn Wire> = match provider_cfg.wire {
                ProviderWire::Google => Box::new(GoogleWire::new(provider_cfg)?),
                ProviderWire::OpenAi => Box::new(OpenAiWire::new(provider_cfg)?),
                other @ ProviderWire::Anthropic => {
                    bail!("wire {other:?} is not yet implemented in this alpha")
                }
            };
            let req = Request {
                model: wire_model,
                system,
                messages: vec![Message::user(prompt)],
                tools: Vec::new(),
                max_output_tokens,
            };

            let mut stream = wire.stream(req).await?;
            while let Some(event) = stream.next().await {
                if let ResponseEvent::TextDelta(text) = event? {
                    let mut stdout = std::io::stdout().lock();
                    write!(stdout, "{text}")?;
                    stdout.flush()?;
                }
            }
            writeln!(std::io::stdout().lock())?;
            Ok(())
        }
        None => {
            println!("ox {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

async fn resolve_provider(
    config_path: Option<PathBuf>,
    model_arg: Option<&str>,
    base_url: Option<String>,
    api_key: Option<String>,
) -> Result<(ProviderConfig, String, Option<u32>)> {
    if let Some(path) = config_path {
        let raw = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let cfg = Config::from_toml(&raw)?;

        let model_key = match model_arg {
            Some(name) => name,
            None => cfg.default_model.as_deref().with_context(|| {
                format!(
                    "no --model specified and no default_model set in {}",
                    path.display()
                )
            })?,
        };

        let model_cfg = cfg
            .models
            .get(model_key)
            .with_context(|| format!("model `{model_key}` not found in {}", path.display()))?;
        let mut provider_cfg = cfg
            .providers
            .get(&model_cfg.provider)
            .with_context(|| {
                format!(
                    "provider `{}` not found in {}",
                    model_cfg.provider,
                    path.display()
                )
            })?
            .clone();

        if let Some(url) = base_url {
            provider_cfg.base_url = Some(url);
        }
        let has_config_credentials = provider_cfg.api_key.is_some()
            || provider_cfg.api_key_file.is_some()
            || provider_cfg.auth_command.is_some();
        if !has_config_credentials && let Some(key) = api_key {
            provider_cfg.api_key = Some(key);
        }

        return Ok((
            provider_cfg,
            model_cfg.model.clone(),
            model_cfg.max_output_tokens,
        ));
    }

    let model = model_arg
        .context("pass --model <id> or --config <path> with default_model")?
        .to_owned();

    Ok((
        ProviderConfig {
            wire: ProviderWire::Google,
            base_url,
            api_key,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
        },
        model,
        None,
    ))
}
