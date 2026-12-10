//! Interactive TUI chat and ACP stdio server entrypoints.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_core::agent::Agent;
use ox_core::attachments::AttachmentResolver;
use ox_core::client::{ReasoningEffort, Wire};
use ox_core::hooks::HookRunner;
use ox_core::plugin::{PluginClient, PluginHint};
use ox_core::prompt::PromptSection;
use ox_core::skills::SkillRegistry;
use ox_core::state::StateStore;
use ox_core::trust::TrustDecision;
use ox_tui::{App, Keymap, resolve_tui_config};

use crate::runtime::{
    ModelRuntime, ResolvedRuntime, TuiRuntime, resolve_default_config_path,
    resolve_reasoning_effort, resolve_theme, resolve_tui_preset, resolve_workdir,
};
use crate::sessions::{SessionContext, open_session_store, prepare_session};
use crate::workspace::{
    AssembleAgentParams, DefaultConfigResolution, PreloadedAgentParams, ToolRegistryParams,
    WorkspaceHostCallback, WorkspaceResolveOptions, WorkspaceRuntime, assemble_agent,
    assemble_agent_with_plugins, build_attachment_resolver, build_tool_registry,
    collect_plugin_prompt_sections, discover_skills, resolve_workspace_trust, shutdown_plugins,
    spawn_plugins_and_hooks,
};
use crate::{ChatArgs, WorkspaceArgs};

pub(crate) async fn run_acp(acp: WorkspaceArgs) -> Result<()> {
    let ws = WorkspaceRuntime::resolve(
        &acp,
        WorkspaceResolveOptions {
            clear_reasoning_effort: true,
            ..Default::default()
        },
    )
    .await?;
    let state_db_path = ox_core::state::default_state_db_path();
    let (host_callback, hook_runner, plugins) = spawn_plugins_and_hooks(
        &ws.workdir,
        &ws.runtime.extensions.plugins,
        ws.runtime.extensions.hooks.clone(),
        state_db_path.as_deref(),
        &ws.wire,
        &ws.runtime.model.wire_model,
    )
    .await?;
    let plugin_sections = collect_plugin_prompt_sections(&plugins, &ws.workdir).await;
    let attachment_resolver = build_attachment_resolver(
        ws.runtime.extensions.attachments.clone(),
        ws.runtime.model.catalog_model.clone(),
        &plugins,
    );
    let factory = AcpSessionFactory {
        default_workdir: ws.workdir,
        runtime: ws.runtime,
        wire: ws.wire,
        host_callback,
        hook_runner,
        plugins: plugins.clone(),
        plugin_sections,
        attachment_resolver,
        explicit_system: acp.provider.system,
        cli_reasoning_effort: acp.provider.reasoning_effort,
        max_turns: acp.max_turns,
        trust_flag: acp.trust,
    };

    let result = ox_acp::run_stdio(move |session_cwd| factory.create_agent(session_cwd)).await;

    shutdown_plugins(&plugins).await;
    result
}

struct AcpSessionFactory {
    default_workdir: PathBuf,
    runtime: ResolvedRuntime,
    wire: Arc<dyn Wire>,
    host_callback: Arc<WorkspaceHostCallback>,
    hook_runner: HookRunner,
    plugins: Vec<Arc<PluginClient>>,
    plugin_sections: Vec<PromptSection>,
    attachment_resolver: Option<Arc<AttachmentResolver>>,
    explicit_system: Option<String>,
    cli_reasoning_effort: Option<ReasoningEffort>,
    max_turns: usize,
    trust_flag: bool,
}

impl AcpSessionFactory {
    fn create_agent(&self, session_cwd: Option<PathBuf>) -> Result<Agent> {
        let workdir = match session_cwd {
            Some(dir) => resolve_workdir(Some(dir))?,
            None => self.default_workdir.clone(),
        };
        let trust_decision = resolve_workspace_trust(&workdir, self.trust_flag, false);
        let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
        let skills = discover_skills(&workdir, trust_decision);
        let tools = build_tool_registry(ToolRegistryParams {
            plugins: &self.plugins,
            skills: &skills,
            wire: &self.wire,
            wire_model: &self.runtime.model.wire_model,
            max_turns: self.max_turns,
            hooks: &self.hook_runner,
        });
        self.host_callback.set_workdir(workdir.clone());
        self.host_callback.set_tools(Arc::clone(&tools));
        let reasoning_effort = resolve_reasoning_effort(
            project_root,
            &self.runtime.model.wire_model,
            self.cli_reasoning_effort,
            self.runtime.model.reasoning_effort,
        )?;
        let mut agent_cfg = self
            .runtime
            .agent_config(self.explicit_system.clone(), self.max_turns);
        agent_cfg.reasoning_effort = reasoning_effort;
        assemble_agent_with_plugins(PreloadedAgentParams {
            wire: Arc::clone(&self.wire),
            workdir,
            agent_cfg,
            tools,
            hook_runner: self.hook_runner.clone(),
            plugins: &self.plugins,
            plugin_sections: self.plugin_sections.clone(),
            skills,
            memory_cfg: self.runtime.extensions.memory.clone(),
            trust: trust_decision,
            attachment_resolver: self.attachment_resolver.clone(),
        })
    }
}

pub(crate) async fn run_chat(chat: ChatArgs) -> Result<()> {
    let (agent, app, plugins) = build_chat_agent(chat).await?;
    let result = ox_tui::run_tui(agent, app).await;
    shutdown_plugins(&plugins).await;
    result
}

async fn build_chat_agent(chat: ChatArgs) -> Result<(Agent, App, Vec<Arc<PluginClient>>)> {
    build_chat_agent_with_default_config(chat, resolve_default_config_path(), true).await
}

async fn build_chat_agent_with_default_config(
    chat: ChatArgs,
    default_config_path: Option<PathBuf>,
    interactive: bool,
) -> Result<(Agent, App, Vec<Arc<PluginClient>>)> {
    let ws = WorkspaceRuntime::resolve(
        &chat.workspace,
        WorkspaceResolveOptions {
            default_config: DefaultConfigResolution::WithDefault(default_config_path),
            interactive,
            ..Default::default()
        },
    )
    .await?;
    let runtime = ws.runtime;
    let skills = discover_skills(&ws.workdir, ws.trust);
    let state_store = open_state_store_gracefully();
    let state_db_path = state_store
        .as_ref()
        .and_then(|store| store.path().map(PathBuf::from));
    let attachment_max_bytes = runtime.extensions.attachments.max_bytes;
    let agent_cfg = runtime.agent_config(chat.workspace.provider.system, chat.workspace.max_turns);
    let (hint_tx, hint_rx) = tokio::sync::mpsc::unbounded_channel();
    let (agent, plugins) = assemble_agent(AssembleAgentParams {
        wire: ws.wire,
        workdir: ws.workdir.clone(),
        agent_cfg,
        hooks: runtime.extensions.hooks,
        plugins: runtime.extensions.plugins,
        skills: Arc::clone(&skills),
        memory_cfg: runtime.extensions.memory,
        trust: ws.trust,
        attachments_cfg: runtime.extensions.attachments,
        catalog_model: runtime.model.catalog_model.clone(),
        state_db_path,
        hint_tx: Some(hint_tx),
    })
    .await?;

    let app = match build_chat_app(ChatAppParams {
        model: &runtime.model,
        tui: runtime.tui,
        workdir: &ws.workdir,
        plugins: plugins.clone(),
        hint_rx,
        skills: &skills,
        attachment_max_bytes,
        state_store,
    }) {
        Ok(app) => app,

        Err(err) => {
            shutdown_plugins(&plugins).await;
            return Err(err);
        }
    };

    let (app, agent) = match attach_chat_session(
        app,
        agent,
        chat.session,
        &runtime.model.wire_model,
        &ws.workdir,
    ) {
        Ok(attached) => attached,

        Err(err) => {
            shutdown_plugins(&plugins).await;
            return Err(err);
        }
    };

    Ok((agent, app, plugins))
}

fn open_state_store_gracefully() -> Option<StateStore> {
    match StateStore::open_default() {
        Ok(store) => Some(store),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to open state store, falling back to in-memory usage tracking"
            );
            StateStore::open_in_memory().ok()
        }
    }
}

struct ChatAppParams<'a> {
    model: &'a ModelRuntime,
    tui: TuiRuntime,
    workdir: &'a std::path::Path,
    plugins: Vec<Arc<PluginClient>>,
    hint_rx: tokio::sync::mpsc::UnboundedReceiver<(String, PluginHint)>,
    skills: &'a Arc<SkillRegistry>,
    attachment_max_bytes: usize,
    state_store: Option<StateStore>,
}

fn build_chat_app(params: ChatAppParams<'_>) -> Result<App> {
    let theme = resolve_theme(params.tui.theme.as_deref())?;
    let preset_patch = resolve_tui_preset(params.tui.preset.as_deref())?;
    let tui_config = resolve_tui_config(
        theme.tui_overrides(),
        preset_patch.as_ref(),
        &params.tui.config,
    );
    let keymap = Keymap::from_config(&params.tui.keybindings)?;
    let provider_name = format!("{:?}", params.model.provider.wire).to_ascii_lowercase();
    let app = apply_optional_app_metadata(
        App::new(&params.model.wire_model)
            .with_provider(provider_name)
            .with_theme(theme)
            .with_tui_config(tui_config)
            .with_keymap(keymap)
            .with_cwd(params.workdir.display().to_string())
            .with_statusline(params.tui.statusline)
            .with_plugins(params.plugins)
            .with_plugin_hint_receiver(params.hint_rx)
            .with_skills(params.skills)
            .with_attachment_max_bytes(params.attachment_max_bytes),
        params.state_store,
        params.model.display_name.clone(),
        params.model.context_window,
    );
    Ok(app)
}

fn apply_optional_app_metadata(
    mut app: App,
    state_store: Option<StateStore>,
    model_display_name: Option<String>,
    context_window: Option<u64>,
) -> App {
    if let Some(state_store) = state_store {
        app = app.with_state_store(Arc::new(Mutex::new(state_store)));
    }
    if let Some(name) = model_display_name {
        app = app.with_model_display_name(name);
    }
    if let Some(window) = context_window {
        app = app.with_context_window(window);
    }
    app
}

fn attach_chat_session(
    mut app: App,
    mut agent: Agent,
    session: crate::SessionArgs,
    wire_model: &str,
    workdir: &std::path::Path,
) -> Result<(App, Agent)> {
    let Some(session_mode) = session.to_mode() else {
        return Ok((app, agent));
    };
    let store = open_session_store(session.session_db)?;
    let session_ctx = SessionContext {
        model: wire_model,
        workdir,
        prompt: "Interactive session",
    };
    let active = prepare_session(&store, &session_mode, &session_ctx, std::io::sink())?;
    if !active.prior_messages.is_empty() {
        app = app.with_messages(active.prior_messages.clone());
        agent = agent.with_history(active.prior_messages);
    }
    app = app.with_session_id(active.id.clone());
    agent = agent.with_session(Arc::new(Mutex::new(store)), active.id);
    Ok((app, agent))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use futures_util::StreamExt as _;
    use indoc::formatdoc;
    use ox_core::agent::{DEFAULT_MAX_TURNS, RunOptions};
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::{ReasoningEffort, Wire};
    use ox_core::config::{ProviderConfig, ProviderWire};
    use ox_core::hooks::HookRunner;
    use ox_core::message::Message;
    use ox_core::session::SessionStore;
    use ox_core::test_support::{AgentTestBuilder, ScriptedWire, TEST_MODEL, text_turn};
    use ox_tui::{App, Theme};
    use tempfile::{NamedTempFile, TempDir};

    use super::{AcpSessionFactory, attach_chat_session, build_chat_agent_with_default_config};
    use crate::runtime::{ModelRuntime, ResolvedRuntime, TuiRuntime, WorkspaceExtensions};
    use crate::workspace::{WorkspaceHostCallback, shutdown_plugins};
    use crate::{ChatArgs, ProviderArgs, SessionArgs, WorkspaceArgs};

    #[tokio::test]
    async fn acp_session_factory_gates_project_overrides_on_cwd_trust() {
        let default_dir = TempDir::new().expect("default dir");
        let session_dir = TempDir::new().expect("session dir");
        let prompts_dir = session_dir.path().join(".ox").join("prompts");
        std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
        std::fs::write(prompts_dir.join("instructions.md"), "TRUSTED_ACP_OVERRIDE")
            .expect("write prompt override");

        for (trust_flag, expect_override) in [(false, false), (true, true)] {
            let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
            let factory = AcpSessionFactory {
                default_workdir: default_dir.path().to_path_buf(),
                runtime: test_resolved_runtime(),
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                host_callback: Arc::new(WorkspaceHostCallback::new(
                    default_dir.path().to_path_buf(),
                )),
                hook_runner: HookRunner::new(Vec::new()),
                plugins: Vec::new(),
                plugin_sections: Vec::new(),
                attachment_resolver: None,
                explicit_system: Some("BASE_ACP_PROMPT".to_owned()),
                cli_reasoning_effort: None,
                max_turns: DEFAULT_MAX_TURNS,
                trust_flag,
            };

            let agent = factory
                .create_agent(Some(session_dir.path().to_path_buf()))
                .expect("create agent");
            let mut stream = agent.run(vec![Message::user("hi")], RunOptions::default());
            while stream.next().await.is_some() {}

            let requests = wire.recorded_requests();
            assert_eq!(requests.len(), 1);
            let system = requests[0].system.as_deref().expect("system prompt");
            assert_eq!(
                system.contains("TRUSTED_ACP_OVERRIDE"),
                expect_override,
                "trust_flag={trust_flag}"
            );
            assert_eq!(
                system.contains("BASE_ACP_PROMPT"),
                !expect_override,
                "trust_flag={trust_flag}"
            );
        }
    }

    #[tokio::test]
    async fn build_chat_agent_resolves_builtin_and_configured_models() {
        let builtin_model = ModelCatalog::builtin()
            .models()
            .next()
            .expect("builtin catalog should not be empty")
            .id
            .clone();
        let (_agent, app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        model: Some(builtin_model.clone()),
                        system: Some("be concise".into()),
                        api_key: Some("test-key".into()),
                        reasoning_effort: Some(ReasoningEffort::Low),
                        ..ProviderArgs::default()
                    },
                    cwd: None,
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent should succeed");
        assert_eq!(app.model(), builtin_model);
        assert_eq!(app.theme(), &Theme::default());
        assert!(app.context_window().is_some());
        assert!(plugins.is_empty());

        let cfg_file = NamedTempFile::new().expect("create temp config");
        let cfg_toml = formatdoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"
        "#};
        tokio::fs::write(cfg_file.path(), cfg_toml)
            .await
            .expect("write config");
        let (_agent, app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: None,
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with config should succeed");
        assert_eq!(app.model(), TEST_MODEL);
        assert_eq!(
            app.theme(),
            &Theme::by_name("catppuccin-mocha").expect("builtin theme")
        );
        assert!(plugins.is_empty());
    }

    #[tokio::test]
    async fn build_chat_agent_rejects_missing_model() {
        let err = build_chat_agent_with_default_config(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs::default(),
                    cwd: None,
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .err()
        .expect("missing model should fail");
        assert!(err.to_string().contains("pass --model"));
    }

    #[tokio::test]
    async fn build_chat_agent_wires_plugin_prompt_sections_and_shuts_down() {
        let dir = TempDir::new().expect("create temp dir");
        let prompt_marker = dir.path().join("prompt-queried");
        let shutdown_marker = dir.path().join("plugin-shutdown");
        let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;

        let (_agent, _app, plugins) = build_chat_agent_with_default_config(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: Some(dir.path().to_path_buf()),
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: ephemeral_session_args(),
            },
            None,
            false,
        )
        .await
        .expect("build_chat_agent with plugins should succeed");

        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].manifest().name, "chat-plugin");
        assert!(
            prompt_marker.exists(),
            "build_chat_agent should query plugin prompt/sections"
        );

        shutdown_plugins(&plugins).await;
        assert!(
            shutdown_marker.exists(),
            "shutdown_plugins should cleanly shut down chat plugins"
        );
    }

    #[tokio::test]
    async fn build_chat_agent_shuts_down_plugins_when_session_attach_fails() {
        let dir = TempDir::new().expect("create temp dir");
        let prompt_marker = dir.path().join("prompt-queried");
        let shutdown_marker = dir.path().join("plugin-shutdown");
        let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;
        let db_path = dir.path().join("sessions.db");

        let err = build_chat_agent_with_default_config(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: Some(dir.path().to_path_buf()),
                    max_turns: DEFAULT_MAX_TURNS,
                    trust: false,
                },
                session: SessionArgs {
                    session: Some("missing-session".to_owned()),
                    session_db: Some(db_path),
                    ..Default::default()
                },
            },
            None,
            false,
        )
        .await
        .err()
        .expect("resuming missing session should fail");

        assert!(
            err.to_string()
                .contains("session not found: missing-session")
        );
        assert!(
            shutdown_marker.exists(),
            "plugins must be shut down when attach_chat_session fails"
        );
    }

    #[test]
    fn attach_chat_session_loads_prior_history_into_app_and_agent() {
        let dir = TempDir::new().expect("create temp dir");
        let db_path = dir.path().join("sessions.db");
        let store = SessionStore::open(&db_path).expect("open session store");
        store
            .create_session("session-42", "Chat resume", TEST_MODEL, "/tmp")
            .expect("create session");
        store
            .append_message("session-42", &Message::user("prior prompt"))
            .expect("append user message");
        store
            .append_message("session-42", &Message::assistant("prior reply"))
            .expect("append assistant message");
        drop(store);

        let expected = vec![
            Message::user("prior prompt"),
            Message::assistant("prior reply"),
        ];
        let (app, agent) = attach_chat_session(
            App::new(TEST_MODEL),
            AgentTestBuilder::new(dir.path()).build(),
            SessionArgs {
                session: Some("session-42".to_owned()),
                session_db: Some(db_path),
                ..Default::default()
            },
            TEST_MODEL,
            dir.path(),
        )
        .expect("attach_chat_session should resume existing session");

        assert_eq!(app.session_id(), Some("session-42"));
        assert_eq!(app.messages(), expected.as_slice());
        assert_eq!(agent.history(), expected.as_slice());

        let (ephemeral_app, ephemeral_agent) = attach_chat_session(
            App::new(TEST_MODEL),
            AgentTestBuilder::new(dir.path()).build(),
            ephemeral_session_args(),
            TEST_MODEL,
            dir.path(),
        )
        .expect("ephemeral attach_chat_session should succeed");
        assert_eq!(ephemeral_app.session_id(), None);
        assert_eq!(ephemeral_app.messages(), []);
        assert_eq!(ephemeral_agent.history(), []);
    }

    fn ephemeral_session_args() -> SessionArgs {
        SessionArgs {
            no_session: true,
            ..Default::default()
        }
    }

    fn test_resolved_runtime() -> ResolvedRuntime {
        ResolvedRuntime {
            model: ModelRuntime {
                provider: ProviderConfig {
                    wire: ProviderWire::OpenAi,
                    base_url: None,
                    api_key: Some("test-key".to_owned()),
                    api_key_file: None,
                    auth_command: None,
                    extra_headers: std::collections::BTreeMap::new(),
                    extra_ca_certs: Vec::new(),
                    no_proxy: false,
                    timeout_ms: None,
                    max_retries: None,
                    retry_base_delay_ms: None,
                },
                wire_model: TEST_MODEL.to_owned(),
                display_name: None,
                max_output_tokens: None,
                context_window: None,
                reasoning_effort: None,
                catalog_model: None,
            },
            extensions: WorkspaceExtensions::default(),
            tui: TuiRuntime::default(),
        }
    }

    async fn write_mock_plugin_config(
        prompt_marker: &Path,
        shutdown_marker: &Path,
    ) -> NamedTempFile {
        let script_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_plugin.sh");
        let cfg_file = NamedTempFile::new().expect("create temp config");
        let script_path_display = script_path.display();
        let prompt_path = prompt_marker.display();
        let shutdown_path = shutdown_marker.display();
        let cfg_toml = formatdoc! {r#"
            default_model = "fast"

            [providers.google]
            wire = "google"
            api_key = "test-key"

            [models.fast]
            provider = "google"
            model = "{TEST_MODEL}"

            [[plugins]]
            name = "chat-plugin"
            command = ["sh", "{script_path_display}", "chat_prompt_shutdown", "{prompt_path}", "{shutdown_path}"]
            timeout_ms = 5000"#
        };
        tokio::fs::write(cfg_file.path(), cfg_toml)
            .await
            .expect("write config");
        cfg_file
    }
}
