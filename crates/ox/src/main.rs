//! CLI entry point for `oxide-code`.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use clap::{Parser, Subcommand};
use futures_util::StreamExt as _;

use ox_core::agent::{Agent, AgentConfig, AgentEvent, AgentStopReason, DEFAULT_MAX_TURNS};
use ox_core::client::anthropic::AnthropicWire;
use ox_core::client::google::GoogleWire;
use ox_core::client::openai::OpenAiWire;
use ox_core::client::{Request, ResponseEvent, Wire};
use ox_core::config::{Config, ProviderConfig, ProviderWire};
use ox_core::message::Message;
use ox_core::tools::{ToolContext, ToolRegistry};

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
        /// Optional API key (prefer provider environment variables or config file).
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Run the multi-turn agent with built-in tools and stream output.
    Run {
        /// Prompt text to send to the agent.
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
        /// Optional API key (prefer provider environment variables or config file).
        #[arg(long)]
        api_key: Option<String>,
        /// Working directory for built-in tools (defaults to current directory).
        #[arg(short = 'C', long)]
        cwd: Option<PathBuf>,
        /// Maximum number of model turns.
        #[arg(long, default_value_t = DEFAULT_MAX_TURNS)]
        max_turns: usize,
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
            let wire = build_wire(provider_cfg)?;
            run_complete(&*wire, wire_model, system, prompt, max_output_tokens).await
        }

        Some(Command::Run {
            prompt,
            config,
            model,
            system,
            base_url,
            api_key,
            cwd,
            max_turns,
        }) => {
            let (provider_cfg, wire_model, max_output_tokens) =
                resolve_provider(config, model.as_deref(), base_url, api_key).await?;
            let wire = build_wire(provider_cfg)?;
            let workdir = match cwd {
                Some(dir) => dir,
                None => std::env::current_dir().context("failed to determine current directory")?,
            };
            let agent_cfg = AgentConfig {
                model: wire_model,
                system,
                max_output_tokens,
                max_turns,
            };
            run_agent(wire, workdir, agent_cfg, prompt).await
        }

        None => {
            println!("ox {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

async fn run_complete(
    wire: &dyn Wire,
    model: String,
    system: Option<String>,
    prompt: String,
    max_output_tokens: Option<u32>,
) -> Result<()> {
    let req = Request {
        model,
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

async fn run_agent(
    wire: Arc<dyn Wire>,
    workdir: PathBuf,
    agent_cfg: AgentConfig,
    prompt: String,
) -> Result<()> {
    let tool_ctx = ToolContext::new(workdir);
    let tools = Arc::new(ToolRegistry::with_defaults());
    let agent = Agent::new(wire, tools, tool_ctx, agent_cfg);
    let mut stream = agent.run(vec![Message::user(prompt)]);
    let mut wrote_text = false;
    let mut ends_with_newline = false;

    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::TextDelta(text) => {
                let mut stdout = std::io::stdout().lock();
                write!(stdout, "{text}")?;
                stdout.flush()?;
                wrote_text = true;
                ends_with_newline = text.ends_with('\n');
            }

            AgentEvent::ToolCallStart { name, .. } => {
                if wrote_text && !ends_with_newline {
                    writeln!(std::io::stdout().lock())?;
                    ends_with_newline = true;
                }
                writeln!(std::io::stderr().lock(), "[tool] {name}")?;
            }

            AgentEvent::ToolResult {
                name,
                content,
                is_error,
                ..
            } => {
                if is_error {
                    writeln!(std::io::stderr().lock(), "[tool:error] {name}: {content}")?;
                }
            }

            AgentEvent::Done { reason, turns, .. } => {
                if wrote_text && !ends_with_newline {
                    writeln!(std::io::stdout().lock())?;
                }
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    writeln!(
                        std::io::stderr().lock(),
                        "warning: max turns ({turns}) reached"
                    )?;
                }
            }

            AgentEvent::Error(err) => {
                return Err(anyhow!("{err}"));
            }

            AgentEvent::ThinkingDelta(_) | AgentEvent::TurnUsage(_) => {}
        }
    }

    Ok(())
}

fn build_wire(provider_cfg: ProviderConfig) -> Result<Arc<dyn Wire>> {
    let wire: Arc<dyn Wire> = match provider_cfg.wire {
        ProviderWire::Anthropic => Arc::new(AnthropicWire::new(provider_cfg)?),
        ProviderWire::Google => Arc::new(GoogleWire::new(provider_cfg)?),
        ProviderWire::OpenAi => Arc::new(OpenAiWire::new(provider_cfg)?),
    };
    Ok(wire)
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
