//! CLI entry point for `oxide-code`.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use futures_util::StreamExt as _;

use ox_core::agent::{Agent, AgentConfig, AgentEvent, AgentStopReason, DEFAULT_MAX_TURNS};
use ox_core::client::anthropic::AnthropicWire;
use ox_core::client::google::GoogleWire;
use ox_core::client::openai::OpenAiWire;
use ox_core::client::{ReasoningEffort, Request, ResponseEvent, Wire};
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

/// Shared prompt and provider selection flags.
#[derive(Debug, Args)]
struct PromptArgs {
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
    /// Optional reasoning effort level (off, minimal, low, medium, high, xhigh, max).
    #[arg(long)]
    reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Send a single prompt to a configured provider and stream the response.
    Complete {
        /// Prompt and provider flags.
        #[command(flatten)]
        common: PromptArgs,
    },
    /// Run the multi-turn agent with built-in tools and stream output.
    Run {
        /// Prompt and provider flags.
        #[command(flatten)]
        common: PromptArgs,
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
        Some(Command::Complete { common }) => {
            let (provider_cfg, wire_model, max_output_tokens, cfg_reasoning_effort) =
                resolve_provider(
                    common.config,
                    common.model.as_deref(),
                    common.base_url,
                    common.api_key,
                )
                .await?;
            let wire = build_wire(provider_cfg)?;
            run_complete(
                &*wire,
                wire_model,
                common.system,
                common.prompt,
                max_output_tokens,
                common.reasoning_effort.or(cfg_reasoning_effort),
            )
            .await
        }

        Some(Command::Run {
            common,
            cwd,
            max_turns,
        }) => {
            let workdir = match cwd {
                Some(dir) => dir,
                None => std::env::current_dir().context("failed to determine current directory")?,
            };
            if !workdir.is_dir() {
                bail!(
                    "working directory does not exist or is not a directory: {}",
                    workdir.display()
                );
            }

            let (provider_cfg, wire_model, max_output_tokens, cfg_reasoning_effort) =
                resolve_provider(
                    common.config,
                    common.model.as_deref(),
                    common.base_url,
                    common.api_key,
                )
                .await?;
            let wire = build_wire(provider_cfg)?;
            let agent_cfg = AgentConfig {
                model: wire_model,
                system: common.system,
                max_output_tokens,
                reasoning_effort: common.reasoning_effort.or(cfg_reasoning_effort),
                max_turns,
            };
            run_agent(wire, workdir, agent_cfg, common.prompt).await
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
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<()> {
    let req = Request {
        model,
        system,
        messages: vec![Message::user(prompt)],
        tools: Vec::new(),
        max_output_tokens,
        reasoning_effort,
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
    let stream = agent.run(vec![Message::user(prompt)]);
    render_agent_stream(stream, std::io::stdout(), std::io::stderr()).await
}

async fn render_agent_stream(
    mut stream: ox_core::agent::AgentEventStream,
    mut stdout: impl std::io::Write,
    mut stderr: impl std::io::Write,
) -> Result<()> {
    let mut wrote_text = false;
    let mut ends_with_newline = false;
    let mut saw_done = false;

    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::TextDelta(text) => {
                if !text.is_empty() {
                    write!(stdout, "{text}")?;
                    stdout.flush()?;
                    wrote_text = true;
                    ends_with_newline = text.ends_with('\n');
                }
            }

            AgentEvent::ToolCallStart { name, .. } => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                    ends_with_newline = true;
                }
                writeln!(stderr, "[tool] {name}")?;
            }

            AgentEvent::ToolResult {
                name,
                content,
                is_error,
                ..
            } => {
                if is_error {
                    writeln!(stderr, "[tool:error] {name}: {content}")?;
                }
            }

            AgentEvent::Done { reason, turns, .. } => {
                saw_done = true;
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    writeln!(stderr, "warning: max turns ({turns}) reached")?;
                }
            }

            AgentEvent::Error(err) => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                return Err(anyhow!("{err}"));
            }

            AgentEvent::ThinkingDelta(_) | AgentEvent::TurnUsage(_) => {}
        }
    }

    if !saw_done {
        bail!("agent stream ended unexpectedly without completing");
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
) -> Result<(ProviderConfig, String, Option<u32>, Option<ReasoningEffort>)> {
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
            model_cfg.reasoning_effort,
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
        None,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use clap::Parser as _;
    use futures_util::stream;
    use indoc::indoc;
    use tempfile::NamedTempFile;

    use ox_core::agent::{AgentEvent, AgentStopReason, DEFAULT_MAX_TURNS};
    use ox_core::client::{ReasoningEffort, StopReason, Usage};
    use ox_core::config::{ProviderConfig, ProviderWire};

    use super::{Cli, Command, build_wire, render_agent_stream, resolve_provider};

    #[test]
    fn cli_parses_run_and_complete_subcommands() {
        let cli = Cli::try_parse_from([
            "ox",
            "run",
            "-p",
            "hello",
            "-m",
            "gemini",
            "-C",
            "/tmp",
            "--max-turns",
            "5",
            "--reasoning-effort",
            "high",
        ])
        .expect("parse ox run");

        match cli.command {
            Some(Command::Run {
                common,
                cwd,
                max_turns,
            }) => {
                assert_eq!(common.prompt, "hello");
                assert_eq!(common.model.as_deref(), Some("gemini"));
                assert_eq!(common.reasoning_effort, Some(ReasoningEffort::High));
                assert_eq!(cwd, Some(PathBuf::from("/tmp")));
                assert_eq!(max_turns, 5);
            }

            other => panic!("expected Run command, got {other:?}"),
        }

        let cli = Cli::try_parse_from(["ox", "run", "-p", "hi"]).expect("parse default ox run");
        assert!(matches!(
            cli.command,
            Some(Command::Run {
                max_turns: DEFAULT_MAX_TURNS,
                cwd: None,
                ..
            })
        ));

        let cli = Cli::try_parse_from(["ox", "complete", "-p", "hi"]).expect("parse ox complete");
        assert!(matches!(cli.command, Some(Command::Complete { .. })));
    }

    #[tokio::test]
    async fn render_agent_stream_formats_text_tools_and_max_turns() {
        let events = vec![
            AgentEvent::ThinkingDelta("plan".into()),
            AgentEvent::TextDelta("Working".into()),
            AgentEvent::TextDelta(String::new()),
            AgentEvent::ToolCallStart {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
            },
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
            AgentEvent::ToolCallStart {
                id: "c2".into(),
                name: "edit".into(),
                arguments: serde_json::json!({}),
            },
            AgentEvent::ToolResult {
                call_id: "c2".into(),
                name: "edit".into(),
                content: "boom".into(),
                is_error: true,
            },
            AgentEvent::TurnUsage(Usage::default()),
            AgentEvent::TextDelta("Done".into()),
            AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 2,
                messages: Vec::new(),
            },
        ];

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_agent_stream(Box::pin(stream::iter(events)), &mut stdout, &mut stderr)
            .await
            .expect("render should succeed");

        assert_eq!(String::from_utf8(stdout).expect("utf8"), "Working\nDone\n");
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            "[tool] read\n[tool] edit\n[tool:error] edit: boom\nwarning: max turns (2) reached\n"
        );
    }

    #[tokio::test]
    async fn render_agent_stream_handles_error_and_unexpected_close() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = render_agent_stream(
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("partial".into()),
                AgentEvent::Error("wire failed".into()),
            ])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("error event must fail");
        assert_eq!(err.to_string(), "wire failed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "partial\n");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = render_agent_stream(
            Box::pin(stream::iter(vec![AgentEvent::TextDelta("hi\n".into())])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("stream closing without Done must fail");
        assert!(err.to_string().contains("ended unexpectedly"));
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "hi\n");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_agent_stream(
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("ok\n".into()),
                AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                },
            ])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("completed stream should succeed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "ok\n");
        assert_eq!(stderr, b"");
    }

    #[test]
    fn build_wire_constructs_all_provider_wires() {
        for wire in [
            ProviderWire::Anthropic,
            ProviderWire::Google,
            ProviderWire::OpenAi,
        ] {
            let cfg = ProviderConfig {
                wire,
                base_url: None,
                api_key: None,
                api_key_file: None,
                auth_command: None,
                extra_headers: BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
            };
            build_wire(cfg).expect("wire should construct");
        }
    }

    #[tokio::test]
    async fn resolve_provider_loads_config_and_applies_overrides() {
        let file = NamedTempFile::new().expect("create temp config");
        let toml = indoc! {r#"
            default_model = "fast"

            [providers.anthropic]
            wire = "anthropic"
            api_key = "from-config"

            [providers.google]
            wire = "google"
            base_url = "https://default.invalid"

            [models.claude]
            provider = "anthropic"
            model = "claude-sonnet-5-5"

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
            max_output_tokens = 2048

            [models.orphan]
            provider = "missing-provider"
            model = "x"
        "#};
        tokio::fs::write(file.path(), toml)
            .await
            .expect("write config");

        // Uses default_model, overrides base_url, and applies fallback api_key when config has none.
        let (provider, model, max_tokens, reasoning_effort) = resolve_provider(
            Some(file.path().to_path_buf()),
            None,
            Some("https://override.invalid".into()),
            Some("cli-key".into()),
        )
        .await
        .expect("resolve default model");
        assert_eq!(provider.wire, ProviderWire::Google);
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://override.invalid")
        );
        assert_eq!(provider.api_key.as_deref(), Some("cli-key"));
        assert_eq!(model, "gemini-4-hydrogen");
        assert_eq!(max_tokens, Some(2048));
        assert_eq!(reasoning_effort, None);

        // Explicit model with existing config credentials does not get overwritten by cli api_key.
        let (provider, model, max_tokens, reasoning_effort) = resolve_provider(
            Some(file.path().to_path_buf()),
            Some("claude"),
            None,
            Some("cli-key".into()),
        )
        .await
        .expect("resolve explicit model");
        assert_eq!(provider.wire, ProviderWire::Anthropic);
        assert_eq!(provider.api_key.as_deref(), Some("from-config"));
        assert_eq!(model, "claude-sonnet-5-5");
        assert_eq!(max_tokens, None);
        assert_eq!(reasoning_effort, None);

        // Unknown model and unknown provider return descriptive errors.
        let err = resolve_provider(Some(file.path().to_path_buf()), Some("unknown"), None, None)
            .await
            .expect_err("unknown model must fail");
        assert!(err.to_string().contains("model `unknown` not found"));

        let err = resolve_provider(Some(file.path().to_path_buf()), Some("orphan"), None, None)
            .await
            .expect_err("unknown provider must fail");
        assert!(
            err.to_string()
                .contains("provider `missing-provider` not found")
        );

        // Missing config file fails with context.
        let err = resolve_provider(
            Some(PathBuf::from("/nonexistent/ox-config.toml")),
            None,
            None,
            None,
        )
        .await
        .expect_err("missing config file must fail");
        assert!(err.to_string().contains("failed to read config"));

        // Config without default_model fails when --model is omitted.
        let no_default = NamedTempFile::new().expect("create temp config");
        tokio::fs::write(no_default.path(), "")
            .await
            .expect("write empty config");
        let err = resolve_provider(Some(no_default.path().to_path_buf()), None, None, None)
            .await
            .expect_err("missing default_model must fail");
        assert!(err.to_string().contains("no default_model set"));
    }

    #[tokio::test]
    async fn resolve_provider_without_config_uses_google_and_requires_model() {
        let (provider, model, max_tokens, reasoning_effort) = resolve_provider(
            None,
            Some("gemini-4-hydrogen"),
            Some("https://example.invalid".into()),
            Some("key".into()),
        )
        .await
        .expect("resolve without config");
        assert_eq!(provider.wire, ProviderWire::Google);
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://example.invalid")
        );
        assert_eq!(provider.api_key.as_deref(), Some("key"));
        assert_eq!(model, "gemini-4-hydrogen");
        assert_eq!(max_tokens, None);
        assert_eq!(reasoning_effort, None);

        let err = resolve_provider(None, None, None, None)
            .await
            .expect_err("missing model without config must fail");
        assert!(err.to_string().contains("pass --model"));
    }
}
