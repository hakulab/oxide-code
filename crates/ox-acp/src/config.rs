//! ACP session mode and `configOptions` serialization, enumeration, and mutation.

use std::str::FromStr as _;
use std::sync::OnceLock;

use anyhow::Context as _;
use ox_core::agent::Agent;
use ox_core::catalog::ModelCatalog;
use ox_core::client::{ReasoningEffort, format_reasoning_effort_unsupported};
use ox_core::config::{
    CONCURRENCY_PRESETS, CONCURRENCY_UNLIMITED, MODEL_SWITCHING_UNAVAILABLE_MESSAGE,
    format_max_parallel_tool_calls, parse_max_parallel_tool_calls,
};
use ox_core::permissions::{AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE, SessionMode};
use ox_core::subagent::{ConfigModelResolver, ModelResolver as _, SpawnError};
use ox_jsonrpc::RpcError;
use serde::{Deserialize, Serialize};

use crate::AcpSession;

const fn default_proxy_client_capabilities() -> bool {
    true
}

/// Frontend configuration decoded from `[acp]` in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpConfig {
    /// When `true` (default), route `fs/*` and `terminal/*` tool calls through the ACP client
    /// when the client advertises the corresponding capabilities during `initialize`.
    #[serde(default = "default_proxy_client_capabilities")]
    pub proxy_client_capabilities: bool,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            proxy_client_capabilities: true,
        }
    }
}

impl AcpConfig {
    /// Decodes an [`AcpConfig`] from the layered `[acp]` TOML table.
    pub fn from_table(table: &toml::Table) -> anyhow::Result<Self> {
        if table.is_empty() {
            return Ok(Self::default());
        }
        toml::Value::Table(table.clone())
            .try_into()
            .context("invalid [acp] configuration")
    }
}

const CONFIG_ID_MODE: &str = "mode";
/// ACP `session/set_config_option` identifier for selecting the active model.
pub const CONFIG_ID_MODEL: &str = "model";
/// ACP `session/set_config_option` identifier for selecting the reasoning effort level.
pub const CONFIG_ID_THOUGHT_LEVEL: &str = "thought_level";
/// ACP `session/set_config_option` identifier for setting parallel tool concurrency.
pub const CONFIG_ID_MAX_PARALLEL_TOOL_CALLS: &str = "max_parallel_tool_calls";
pub(crate) const THOUGHT_LEVEL_DEFAULT: &str = "default";

/// ACP `SessionModeState` advertised in `session/new` and `session/load`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionModeState {
    current_mode_id: String,
    available_modes: Vec<SessionModeOption>,
}

/// Single entry inside [`SessionModeState::available_modes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionModeOption {
    id: String,
    name: String,
    description: String,
}

/// Optional metadata attached to a [`SessionConfigOption`] under `_meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionConfigOptionMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window: Option<u64>,
}

/// Optional metadata attached to a [`SessionConfigSelectOption`] under `_meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionConfigSelectOptionMeta {
    display_name: String,
}

/// ACP `SessionConfigOption` (`select` kind) advertised in `configOptions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionConfigOption {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    category: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
    current_value: String,
    options: Vec<SessionConfigSelectOption>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<SessionConfigOptionMeta>,
}

impl SessionConfigOption {
    pub(crate) fn current_value(&self) -> &str {
        &self.current_value
    }

    pub(crate) fn option_values(&self) -> impl Iterator<Item = &str> {
        self.options.iter().map(|opt| opt.value.as_str())
    }
}

/// Single choice inside [`SessionConfigOption::options`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionConfigSelectOption {
    value: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<SessionConfigSelectOptionMeta>,
}

/// Outcome of applying a `session/set_mode` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModeChangeResult {
    pub(crate) changed: bool,
    pub(crate) mode: SessionMode,
}

/// Outcome of applying a `session/set_config_option` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConfigChangeResult {
    pub(crate) changed: bool,
    pub(crate) mode_changed: Option<SessionMode>,
}

/// Builds the ACP `modes` state for `agent`.
#[must_use]
pub(crate) fn build_mode_state(agent: &Agent) -> SessionModeState {
    let has_classifier = agent.hooks().has_permission_classifier();
    let current = agent.session_mode();
    let available_modes = SessionMode::available(has_classifier)
        .iter()
        .map(|&mode| SessionModeOption {
            id: mode.as_str().to_owned(),
            name: mode.display_name().to_owned(),
            description: mode.description().to_owned(),
        })
        .collect();
    SessionModeState {
        current_mode_id: current.as_str().to_owned(),
        available_modes,
    }
}

/// Builds the ACP `configOptions` array for `session`.
#[must_use]
pub(crate) fn build_config_options(session: &AcpSession) -> Vec<SessionConfigOption> {
    let mut options = Vec::with_capacity(4);
    options.push(build_mode_config_option(session.agent()));
    options.push(build_model_config_option(session));
    if let Some(thought_level) = build_thought_level_config_option(
        session.agent(),
        session.model_resolver(),
        session.active_model_key(),
    ) {
        options.push(thought_level);
    }
    options.push(build_max_parallel_tool_calls_config_option(session.agent()));
    options
}

/// Validates and applies a [`SessionMode`] update on `agent`.
pub(crate) fn apply_session_mode(
    agent: &mut Agent,
    raw_mode: &str,
) -> Result<ModeChangeResult, RpcError> {
    let mode = SessionMode::from_str(raw_mode).map_err(RpcError::invalid_params)?;
    if mode == SessionMode::Auto && !agent.hooks().has_permission_classifier() {
        return Err(RpcError::invalid_params(
            AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE,
        ));
    }
    let previous = agent.session_mode();
    agent.set_session_mode(mode);
    Ok(ModeChangeResult {
        changed: previous != mode,
        mode,
    })
}

/// Validates and applies a `session/set_config_option` update on `session`.
pub(crate) fn apply_config_option(
    session: &mut AcpSession,
    config_id: &str,
    value: &str,
) -> Result<ConfigChangeResult, RpcError> {
    match config_id {
        CONFIG_ID_MODE => {
            let outcome = apply_session_mode(session.agent_mut(), value)?;
            Ok(ConfigChangeResult {
                changed: outcome.changed,
                mode_changed: outcome.changed.then_some(outcome.mode),
            })
        }

        CONFIG_ID_MODEL => apply_model_option(session, value),

        CONFIG_ID_THOUGHT_LEVEL => apply_thought_level_option(session, value),

        CONFIG_ID_MAX_PARALLEL_TOOL_CALLS => apply_max_parallel_tool_calls_option(session, value),

        other => Err(RpcError::invalid_params(format!(
            "unknown config option `{other}`: expected one of {CONFIG_ID_MODE}, {CONFIG_ID_MODEL}, {CONFIG_ID_THOUGHT_LEVEL}, {CONFIG_ID_MAX_PARALLEL_TOOL_CALLS}"
        ))),
    }
}

fn build_mode_config_option(agent: &Agent) -> SessionConfigOption {
    let has_classifier = agent.hooks().has_permission_classifier();
    let current = agent.session_mode();
    let options = SessionMode::available(has_classifier)
        .iter()
        .map(|&mode| SessionConfigSelectOption {
            value: mode.as_str().to_owned(),
            name: mode.display_name().to_owned(),
            description: Some(mode.description().to_owned()),
            meta: None,
        })
        .collect();
    SessionConfigOption {
        id: CONFIG_ID_MODE.to_owned(),
        name: "Mode".to_owned(),
        description: Some("Session execution and tool approval posture".to_owned()),
        category: CONFIG_ID_MODE,
        kind: "select",
        current_value: current.as_str().to_owned(),
        options,
        meta: None,
    }
}

fn build_model_config_option(session: &AcpSession) -> SessionConfigOption {
    let agent = session.agent();
    let resolver = session.model_resolver();
    let active_model_key = session.active_model_key();
    let active_wire_model = agent.config().model.as_str();
    let current_value = resolve_current_model_value(active_wire_model, resolver, active_model_key);
    let catalog = catalog_for(resolver);
    let mut options = Vec::new();
    let mut current_present = false;

    if let Some(resolver) = resolver {
        for (key, cfg) in resolver.models() {
            if key == &current_value {
                current_present = true;
            }
            let option_desc = catalog.describe_model_option(key, cfg);
            let meta = option_desc
                .display_name
                .map(|display_name| SessionConfigSelectOptionMeta { display_name });
            options.push(SessionConfigSelectOption {
                value: key.clone(),
                name: key.clone(),
                description: option_desc.description,
                meta,
            });
        }
    }

    if !current_present {
        let resolved_display_name = catalog
            .get(active_wire_model)
            .map(|entry| entry.display_name().to_owned());
        let name = resolved_display_name
            .clone()
            .unwrap_or_else(|| current_value.clone());
        let meta = resolved_display_name
            .map(|display_name| SessionConfigSelectOptionMeta { display_name });
        options.insert(
            0,
            SessionConfigSelectOption {
                value: current_value.clone(),
                name,
                description: None,
                meta,
            },
        );
    }

    let display_name = crate::commands::resolve_session_model_display_name(session);
    let context_window = agent.config().context_window.filter(|&w| w > 0);
    let meta =
        (display_name.is_some() || context_window.is_some()).then_some(SessionConfigOptionMeta {
            display_name,
            context_window,
        });

    SessionConfigOption {
        id: CONFIG_ID_MODEL.to_owned(),
        name: "Model".to_owned(),
        description: Some("Active language model for this session".to_owned()),
        category: CONFIG_ID_MODEL,
        kind: "select",
        current_value,
        options,
        meta,
    }
}

pub(crate) fn build_thought_level_config_option(
    agent: &Agent,
    resolver: Option<&ConfigModelResolver>,
    active_model_key: Option<&str>,
) -> Option<SessionConfigOption> {
    let levels = supported_efforts_for_active_model(agent, resolver, active_model_key);
    if levels.is_empty() {
        return None;
    }

    let current_value = agent
        .config()
        .reasoning_effort
        .filter(|effort| levels.contains(effort))
        .map_or_else(
            || THOUGHT_LEVEL_DEFAULT.to_owned(),
            |effort| effort.to_string(),
        );

    let mut options = Vec::with_capacity(levels.len() + 1);
    options.push(SessionConfigSelectOption {
        value: THOUGHT_LEVEL_DEFAULT.to_owned(),
        name: "Default".to_owned(),
        description: Some("Use the provider or model default reasoning effort".to_owned()),
        meta: None,
    });
    for level in levels {
        options.push(SessionConfigSelectOption {
            value: level.to_string(),
            name: reasoning_effort_display_name(level).to_owned(),
            description: None,
            meta: None,
        });
    }

    Some(SessionConfigOption {
        id: CONFIG_ID_THOUGHT_LEVEL.to_owned(),
        name: "Reasoning effort".to_owned(),
        description: Some("Reasoning effort budget for model responses".to_owned()),
        category: CONFIG_ID_THOUGHT_LEVEL,
        kind: "select",
        current_value,
        options,
        meta: None,
    })
}

fn build_max_parallel_tool_calls_config_option(agent: &Agent) -> SessionConfigOption {
    let current = agent.max_parallel_tool_calls();
    let current_value = format_max_parallel_tool_calls(current);
    let mut options = Vec::with_capacity(CONCURRENCY_PRESETS.len() + 2);
    options.push(SessionConfigSelectOption {
        value: CONCURRENCY_UNLIMITED.to_owned(),
        name: "Unlimited".to_owned(),
        description: Some("Run all parallel-safe tool calls concurrently".to_owned()),
        meta: None,
    });
    for limit in CONCURRENCY_PRESETS
        .iter()
        .copied()
        .chain(current.filter(|c| !CONCURRENCY_PRESETS.contains(c)))
    {
        let label = limit.to_string();
        options.push(SessionConfigSelectOption {
            value: label.clone(),
            name: label,
            description: None,
            meta: None,
        });
    }

    SessionConfigOption {
        id: CONFIG_ID_MAX_PARALLEL_TOOL_CALLS.to_owned(),
        name: "Parallel tool concurrency".to_owned(),
        description: Some("Maximum number of parallel-safe tool calls run concurrently".to_owned()),
        category: "other",
        kind: "select",
        current_value,
        options,
        meta: None,
    }
}

fn apply_model_option(
    session: &mut AcpSession,
    raw_value: &str,
) -> Result<ConfigChangeResult, RpcError> {
    let target = raw_value.trim();
    if target.is_empty() {
        return Err(RpcError::invalid_params("model value must not be empty"));
    }

    let prev_wire_model = session.agent().config().model.clone();
    let prev_effort = session.agent().config().reasoning_effort;
    let prev_active_key = session.active_model_key().map(str::to_owned);
    let current_value = resolve_current_model_value(
        &prev_wire_model,
        session.model_resolver(),
        prev_active_key.as_deref(),
    );

    if target == current_value {
        return Ok(ConfigChangeResult {
            changed: false,
            mode_changed: None,
        });
    }

    let Some(resolver) = session.model_resolver_arc() else {
        return Err(RpcError::invalid_params(
            MODEL_SWITCHING_UNAVAILABLE_MESSAGE,
        ));
    };

    let is_configured = resolver.models().contains_key(target);
    if !is_configured {
        let message = if resolver.models().is_empty() {
            format!("unknown model `{target}`")
        } else {
            let available = resolver
                .models()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            format!("unknown model `{target}`: expected one of {available}")
        };
        return Err(RpcError::invalid_params(message));
    }

    let switched = resolver
        .resolve(None, Some(target), prev_effort)
        .map_err(|err| match err {
            SpawnError::UnknownProfile(_) | SpawnError::UnknownProvider { .. } => {
                RpcError::invalid_params(err.to_string())
            }
            other => crate::internal_error(other),
        })?;
    let next_active_key = Some(target.to_owned());
    resolver.set_default_target_with_key(switched.clone(), next_active_key.clone());
    session.agent_mut().apply_model_target(&switched);
    session.set_active_model_key(next_active_key.clone());
    let next_provider = resolver
        .models()
        .get(target)
        .map(|cfg| cfg.provider.clone())
        .or_else(|| switched.provider.clone());
    session.set_provider(next_provider);
    session.notify_model_change(&switched);

    let changed = prev_wire_model != switched.model
        || prev_effort != switched.reasoning_effort
        || prev_active_key != next_active_key;
    Ok(ConfigChangeResult {
        changed,
        mode_changed: None,
    })
}

fn apply_thought_level_option(
    session: &mut AcpSession,
    raw_value: &str,
) -> Result<ConfigChangeResult, RpcError> {
    let model = session.agent().config().model.clone();
    let supported = supported_efforts_for_active_model(
        session.agent(),
        session.model_resolver(),
        session.active_model_key(),
    );
    if supported.is_empty() {
        return Err(RpcError::invalid_params(
            format_reasoning_effort_unsupported(&model),
        ));
    }

    let trimmed = raw_value.trim();
    let requested = if trimmed.eq_ignore_ascii_case(THOUGHT_LEVEL_DEFAULT) {
        None
    } else {
        let effort = ReasoningEffort::from_str(trimmed).map_err(RpcError::invalid_params)?;
        if !supported.contains(&effort) {
            let allowed = supported
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(RpcError::invalid_params(format!(
                "unsupported reasoning effort `{effort}` for model `{model}`: expected default or one of {allowed}"
            )));
        }
        Some(effort)
    };

    let previous = session.agent().config().reasoning_effort;
    session.agent_mut().set_reasoning_effort(requested);
    Ok(ConfigChangeResult {
        changed: previous != requested,
        mode_changed: None,
    })
}

fn apply_max_parallel_tool_calls_option(
    session: &mut AcpSession,
    raw_value: &str,
) -> Result<ConfigChangeResult, RpcError> {
    let requested = parse_max_parallel_tool_calls(raw_value).map_err(RpcError::invalid_params)?;
    let previous = session.agent().max_parallel_tool_calls();
    session.agent_mut().set_max_parallel_tool_calls(requested);
    Ok(ConfigChangeResult {
        changed: previous != requested,
        mode_changed: None,
    })
}

fn supported_efforts_for_active_model(
    agent: &Agent,
    resolver: Option<&ConfigModelResolver>,
    active_model_key: Option<&str>,
) -> Vec<ReasoningEffort> {
    let active_entry = match resolver {
        Some(resolver) => resolver.catalog_model_for(active_model_key, &agent.config().model),
        None => catalog_for(None).get(&agent.config().model),
    };
    match active_entry {
        Some(model) => model.effective_supported_efforts(),
        None => ReasoningEffort::ALL.to_vec(),
    }
}

fn resolve_current_model_value(
    active_wire_model: &str,
    resolver: Option<&ConfigModelResolver>,
    active_model_key: Option<&str>,
) -> String {
    if let Some(resolver) = resolver {
        if let Some(key) = active_model_key
            && resolver.models().contains_key(key)
        {
            return key.to_owned();
        }
        if let Some((key, _)) = resolver
            .models()
            .iter()
            .find(|(_, cfg)| cfg.model == active_wire_model)
        {
            return key.clone();
        }
    }
    active_wire_model.to_owned()
}

fn catalog_for(resolver: Option<&ConfigModelResolver>) -> &ModelCatalog {
    match resolver {
        Some(resolver) => resolver.catalog(),
        None => builtin_catalog(),
    }
}

pub(crate) fn builtin_catalog() -> &'static ModelCatalog {
    static CATALOG: OnceLock<ModelCatalog> = OnceLock::new();
    CATALOG.get_or_init(ModelCatalog::builtin)
}

const fn reasoning_effort_display_name(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "Off",
        ReasoningEffort::Low => "Low",
        ReasoningEffort::Medium => "Medium",
        ReasoningEffort::High => "High",
        ReasoningEffort::Xhigh => "Extra High",
        ReasoningEffort::Max => "Max",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use indoc::indoc;
    use ox_core::catalog::ModelCatalog;
    use ox_core::client::{ReasoningEffort, Wire};
    use ox_core::config::{ModelConfig, ProviderConfig, ProviderWire};
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
    use ox_core::permissions::SessionMode;
    use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget};
    use ox_core::test_support::{AgentTestBuilder, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT};
    use ox_jsonrpc::INVALID_PARAMS;
    use tempfile::TempDir;

    use super::{
        CONFIG_ID_MAX_PARALLEL_TOOL_CALLS, CONFIG_ID_MODE, CONFIG_ID_MODEL,
        CONFIG_ID_THOUGHT_LEVEL, THOUGHT_LEVEL_DEFAULT, apply_config_option, apply_session_mode,
        build_config_options, build_mode_state,
    };
    use crate::AcpSession;

    #[test]
    fn build_mode_state_and_apply_mode_respect_permission_classifier_availability() {
        let dir = TempDir::new().expect("tempdir");

        let mut without_classifier = AgentTestBuilder::new(dir.path()).build();
        let state = build_mode_state(&without_classifier);
        assert_eq!(state.current_mode_id, "manual");
        let ids: Vec<&str> = state
            .available_modes
            .iter()
            .map(|mode| mode.id.as_str())
            .collect();
        assert_eq!(ids, vec!["manual", "plan", "yolo"]);

        let err = apply_session_mode(&mut without_classifier, "auto")
            .expect_err("auto must be rejected without permission classifier");
        assert_eq!(err.code, INVALID_PARAMS);
        assert_eq!(without_classifier.session_mode(), SessionMode::Manual);

        let changed =
            apply_session_mode(&mut without_classifier, "plan").expect("plan mode should succeed");
        assert!(changed.changed);
        assert_eq!(changed.mode, SessionMode::Plan);
        assert_eq!(without_classifier.session_mode(), SessionMode::Plan);

        let unchanged = apply_session_mode(&mut without_classifier, "plan")
            .expect("re-selecting current mode should succeed");
        assert!(!unchanged.changed);

        let hooks = HookRunner::new(vec![HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: Vec::new(),
            command: vec!["true".to_owned()],
            timeout_ms: Some(1_000),
            on_error: HookErrorPolicy::default(),
        }]);
        let mut with_classifier = AgentTestBuilder::new(dir.path())
            .session_mode(SessionMode::Auto)
            .build()
            .with_hooks(hooks);
        let state = build_mode_state(&with_classifier);
        assert_eq!(state.current_mode_id, "auto");
        let ids: Vec<&str> = state
            .available_modes
            .iter()
            .map(|mode| mode.id.as_str())
            .collect();
        assert_eq!(ids, vec!["auto", "plan", "manual", "yolo"]);

        let switched = apply_session_mode(&mut with_classifier, "manual")
            .expect("manual should succeed with classifier");
        assert!(switched.changed);
        let back_to_auto = apply_session_mode(&mut with_classifier, "auto")
            .expect("auto should succeed with classifier");
        assert!(back_to_auto.changed);
        assert_eq!(with_classifier.session_mode(), SessionMode::Auto);
    }

    #[test]
    fn build_and_apply_config_options_cover_model_switching_and_thought_level_clamping() {
        let dir = TempDir::new().expect("tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let resolver = test_model_resolver(Arc::clone(&wire), Some(ReasoningEffort::High));

        let observed_models = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed_models);
        let agent = AgentTestBuilder::new(dir.path()).wire(wire).build();
        let mut session = AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("primary")
            .with_on_model_change(move |target| {
                observed_clone
                    .lock()
                    .expect("lock observed")
                    .push(target.model.clone());
            });

        let initial = build_config_options(&session);
        assert_eq!(initial.len(), 4);
        assert_eq!(initial[0].id, CONFIG_ID_MODE);
        assert_eq!(initial[0].current_value, "manual");
        assert_eq!(initial[1].id, CONFIG_ID_MODEL);
        assert_eq!(initial[1].current_value, "primary");
        assert_eq!(initial[2].id, CONFIG_ID_THOUGHT_LEVEL);
        assert_eq!(initial[2].current_value, THOUGHT_LEVEL_DEFAULT);
        assert_eq!(initial[3].id, CONFIG_ID_MAX_PARALLEL_TOOL_CALLS);
        assert_eq!(initial[3].current_value, "unlimited");
        let effort_values: Vec<&str> = initial[2]
            .options
            .iter()
            .map(|opt| opt.value.as_str())
            .collect();
        assert_eq!(effort_values, vec!["default", "low", "medium", "high"]);

        let reselect = apply_config_option(&mut session, CONFIG_ID_MODEL, "primary")
            .expect("re-selecting active model should be a no-op");
        assert!(!reselect.changed);
        assert_eq!(session.agent().config().reasoning_effort, None);
        assert!(observed_models.lock().expect("lock observed").is_empty());

        let unsupported_effort = apply_config_option(&mut session, CONFIG_ID_THOUGHT_LEVEL, "max")
            .expect_err("max is unsupported for bounded primary model");
        assert_eq!(unsupported_effort.code, INVALID_PARAMS);

        let set_effort = apply_config_option(&mut session, CONFIG_ID_THOUGHT_LEVEL, "high")
            .expect("high is supported");
        assert!(set_effort.changed);
        assert_eq!(
            session.agent().config().reasoning_effort,
            Some(ReasoningEffort::High)
        );

        let reset_effort =
            apply_config_option(&mut session, CONFIG_ID_THOUGHT_LEVEL, THOUGHT_LEVEL_DEFAULT)
                .expect("default resets effort to None");
        assert!(reset_effort.changed);
        assert_eq!(session.agent().config().reasoning_effort, None);

        let unknown_model = apply_config_option(&mut session, CONFIG_ID_MODEL, "missing")
            .expect_err("unknown model must fail with INVALID_PARAMS");
        assert_eq!(unknown_model.code, INVALID_PARAMS);
        assert!(
            unknown_model.message.contains("unknown model `missing`")
                && unknown_model.message.contains("plain")
                && unknown_model.message.contains("primary"),
            "unexpected unknown model error: {}",
            unknown_model.message
        );

        let switched = apply_config_option(&mut session, CONFIG_ID_MODEL, "plain")
            .expect("switching to configured plain model should succeed");
        assert!(switched.changed);
        assert_eq!(session.agent().config().model, TEST_MODEL_ALT);
        assert_eq!(session.active_model_key(), Some("plain"));
        assert_eq!(
            *observed_models.lock().expect("lock observed"),
            vec![TEST_MODEL_ALT.to_owned()]
        );

        let after_switch = build_config_options(&session);
        assert_eq!(after_switch.len(), 3);
        assert_eq!(after_switch[1].current_value, "plain");
        assert_eq!(after_switch[2].id, CONFIG_ID_MAX_PARALLEL_TOOL_CALLS);
        let err = apply_config_option(&mut session, CONFIG_ID_THOUGHT_LEVEL, "low")
            .expect_err("thought_level must be rejected on non-reasoning model");
        assert_eq!(err.code, INVALID_PARAMS);

        let unknown_cfg = apply_config_option(&mut session, "unknown_id", "value")
            .expect_err("unknown configId must fail");
        assert_eq!(unknown_cfg.code, INVALID_PARAMS);
        assert!(
            unknown_cfg
                .message
                .contains("unknown config option `unknown_id`")
                && unknown_cfg.message.contains(CONFIG_ID_MODE)
                && unknown_cfg.message.contains(CONFIG_ID_MODEL)
                && unknown_cfg.message.contains(CONFIG_ID_THOUGHT_LEVEL)
                && unknown_cfg
                    .message
                    .contains(CONFIG_ID_MAX_PARALLEL_TOOL_CALLS),
            "unexpected unknown config option error: {}",
            unknown_cfg.message
        );
    }

    #[test]
    fn build_thought_level_falls_back_to_default_when_effort_is_out_of_range() {
        let dir = TempDir::new().expect("tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let resolver = test_model_resolver(Arc::clone(&wire), None);
        let mut agent = AgentTestBuilder::new(dir.path()).wire(wire).build();
        agent.set_reasoning_effort(Some(ReasoningEffort::Max));
        let session = AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("primary");

        let options = build_config_options(&session);
        assert_eq!(options[2].id, CONFIG_ID_THOUGHT_LEVEL);
        assert_eq!(options[2].current_value, THOUGHT_LEVEL_DEFAULT);
    }

    #[test]
    fn max_parallel_tool_calls_config_option_preserves_custom_value_and_validates_updates() {
        let dir = TempDir::new().expect("tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let mut config = ox_core::agent::AgentConfig::new(TEST_MODEL);
        config.max_parallel_tool_calls = Some(6);
        let agent = AgentTestBuilder::new(dir.path())
            .wire(wire)
            .config(config)
            .build();
        let mut session = AcpSession::new(agent);

        let options = build_config_options(&session);
        let concurrency = options
            .iter()
            .find(|opt| opt.id == CONFIG_ID_MAX_PARALLEL_TOOL_CALLS)
            .expect("max_parallel_tool_calls option");
        assert_eq!(concurrency.category, "other");
        assert_eq!(concurrency.kind, "select");
        assert_eq!(concurrency.current_value, "6");
        let values: Vec<&str> = concurrency.option_values().collect();
        assert_eq!(values, vec!["unlimited", "1", "2", "4", "8", "16", "6"]);

        let same = apply_config_option(&mut session, CONFIG_ID_MAX_PARALLEL_TOOL_CALLS, "6")
            .expect("re-selecting current limit should succeed");
        assert!(!same.changed);
        assert_eq!(same.mode_changed, None);

        let set_four = apply_config_option(&mut session, CONFIG_ID_MAX_PARALLEL_TOOL_CALLS, "4")
            .expect("setting limit 4 should succeed");
        assert!(set_four.changed);
        assert_eq!(session.agent().max_parallel_tool_calls(), Some(4));

        let unlimited =
            apply_config_option(&mut session, CONFIG_ID_MAX_PARALLEL_TOOL_CALLS, "UNLIMITED")
                .expect("setting unlimited should succeed");
        assert!(unlimited.changed);
        assert_eq!(session.agent().max_parallel_tool_calls(), None);

        for invalid in ["", "0", "-2", "abc"] {
            let err = apply_config_option(&mut session, CONFIG_ID_MAX_PARALLEL_TOOL_CALLS, invalid)
                .expect_err("invalid concurrency must fail");
            assert_eq!(err.code, INVALID_PARAMS);
        }
    }

    #[test]
    fn build_config_options_emits_model_meta_and_updates_on_switch() {
        let dir = TempDir::new().expect("tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let resolver = test_model_resolver(Arc::clone(&wire), None);
        let mut config = ox_core::agent::AgentConfig::new(TEST_MODEL);
        config.context_window = Some(128_000);
        let agent = AgentTestBuilder::new(dir.path())
            .wire(wire)
            .config(config)
            .build();
        let mut session = AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("primary");

        let initial = serde_json::to_value(build_config_options(&session)).expect("serialize");
        let opts = initial.as_array().expect("configOptions array");
        assert!(opts[0].get("_meta").is_none());
        assert!(opts[2].get("_meta").is_none());

        let model_opt = &opts[1];
        assert_eq!(model_opt["_meta"]["displayName"], "Primary Test");
        assert_eq!(model_opt["_meta"]["contextWindow"], 128_000);
        let select_opts = model_opt["options"].as_array().expect("model options");
        let plain_opt = select_opts
            .iter()
            .find(|item| item["value"] == "plain")
            .expect("plain option");
        assert_eq!(plain_opt["name"], "plain");
        assert_eq!(plain_opt["_meta"]["displayName"], "Plain Alt");
        let primary_opt = select_opts
            .iter()
            .find(|item| item["value"] == "primary")
            .expect("primary option");
        assert_eq!(primary_opt["name"], "primary");
        assert_eq!(primary_opt["_meta"]["displayName"], "Primary Test");

        let switched = apply_config_option(&mut session, CONFIG_ID_MODEL, "plain")
            .expect("switching to plain should succeed");
        assert!(switched.changed);

        let after = serde_json::to_value(build_config_options(&session)).expect("serialize");
        let after_model = &after.as_array().expect("configOptions array")[1];
        assert_eq!(after_model["currentValue"], "plain");
        assert_eq!(after_model["_meta"]["displayName"], "Plain Alt");
        assert_eq!(after_model["_meta"]["contextWindow"], 64_000);
    }

    #[test]
    fn build_config_options_omits_meta_when_model_is_uncataloged_and_window_absent() {
        let dir = TempDir::new().expect("tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let agent = AgentTestBuilder::new(dir.path())
            .wire(wire)
            .model("uncataloged-model")
            .build();
        let session = AcpSession::new(agent);

        let serialized = serde_json::to_value(build_config_options(&session)).expect("serialize");
        let model_opt = serialized
            .as_array()
            .expect("configOptions array")
            .iter()
            .find(|opt| opt["id"] == CONFIG_ID_MODEL)
            .expect("model option");
        assert!(model_opt.get("_meta").is_none());
        let first_choice = &model_opt["options"][0];
        assert_eq!(first_choice["value"], "uncataloged-model");
        assert!(first_choice.get("_meta").is_none());
    }

    #[test]
    fn build_model_config_option_resolves_display_names_and_deduplicates_provider() {
        let dir = TempDir::new().expect("tempdir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "test-model"
            name = "Primary Test"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
            supports_reasoning = false
        "#})
        .expect("parse catalog");
        let models = BTreeMap::from([
            (
                "Primary Test".to_owned(),
                test_model_cfg("openai", TEST_MODEL),
            ),
            ("alias".to_owned(), test_model_cfg("openai", TEST_MODEL)),
            ("openai".to_owned(), test_model_cfg("openai", "openai")),
            (
                "openai/custom".to_owned(),
                test_model_cfg("openai", "raw-wire"),
            ),
            (
                "openai/fast".to_owned(),
                test_model_cfg("openai", TEST_MODEL),
            ),
            (
                "openai:fast".to_owned(),
                test_model_cfg("openai", TEST_MODEL),
            ),
            (
                "openai/uncataloged".to_owned(),
                test_model_cfg("openai", "openai/uncataloged"),
            ),
            (
                "openai-extra/fast".to_owned(),
                test_model_cfg("openai", TEST_MODEL),
            ),
        ]);
        let resolver = Arc::new(ConfigModelResolver::new(
            Arc::clone(&wire),
            Some("openai".to_owned()),
            test_default_target(&wire),
            BTreeMap::new(),
            models,
            BTreeMap::new(),
            catalog,
        ));
        let agent = AgentTestBuilder::new(dir.path()).wire(wire).build();
        let session = AcpSession::new(agent)
            .with_model_resolver(resolver)
            .with_active_model_key("openai/fast");

        let serialized = serde_json::to_value(build_config_options(&session)).expect("serialize");
        let model_opt = serialized
            .as_array()
            .expect("configOptions array")
            .iter()
            .find(|opt| opt["id"] == CONFIG_ID_MODEL)
            .expect("model option");
        let by_value: BTreeMap<&str, &serde_json::Value> = model_opt["options"]
            .as_array()
            .expect("model options")
            .iter()
            .map(|opt| (opt["value"].as_str().expect("value string"), opt))
            .collect();

        for (key, expected_desc, expected_meta) in [
            ("Primary Test", Some("openai"), Some("Primary Test")),
            ("alias", Some("Primary Test (openai)"), Some("Primary Test")),
            ("openai", None, None),
            (
                "openai-extra/fast",
                Some("Primary Test (openai)"),
                Some("Primary Test"),
            ),
            ("openai/custom", Some("raw-wire"), None),
            ("openai/fast", Some("Primary Test"), Some("Primary Test")),
            ("openai/uncataloged", None, None),
            ("openai:fast", Some("Primary Test"), Some("Primary Test")),
        ] {
            let opt = by_value[key];
            assert_eq!(opt["value"].as_str(), Some(key), "{key}");
            assert_eq!(opt["name"].as_str(), Some(key), "{key}");
            assert_eq!(
                opt.get("description").and_then(serde_json::Value::as_str),
                expected_desc,
                "{key}"
            );
            assert_eq!(
                opt.pointer("/_meta/displayName")
                    .and_then(serde_json::Value::as_str),
                expected_meta,
                "{key}"
            );
        }
    }

    fn test_default_target(wire: &Arc<dyn Wire>) -> ResolvedModelTarget {
        ResolvedModelTarget {
            wire: Arc::clone(wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: Some("Primary Test".to_owned()),
            context_window: Some(128_000),
            max_output_tokens: Some(16_384),
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        }
    }

    fn test_model_cfg(provider: &str, wire_model: &str) -> ModelConfig {
        ModelConfig {
            provider: provider.to_owned(),
            model: wire_model.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
        }
    }

    fn test_model_resolver(
        wire: Arc<dyn Wire>,
        primary_default_effort: Option<ReasoningEffort>,
    ) -> Arc<ConfigModelResolver> {
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "test-model"
            name = "Primary Test"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
            supports_reasoning = true
            supported_efforts = ["low", "medium", "high"]

            [[models]]
            id = "test-model-alt"
            name = "Plain Alt"
            provider_wire = "openai"
            context_window = 64000
            max_output_tokens = 8192
            supports_reasoning = false
        "#})
        .expect("parse catalog");

        let mut providers = BTreeMap::new();
        providers.insert(
            "test-provider".to_owned(),
            ProviderConfig {
                wire: ProviderWire::OpenAi,
                base_url: Some("https://example.com/v1".to_owned()),
                api_key: Some("test-key".to_owned()),
                api_key_file: None,
                auth_plugin: None,
                auth_account: None,
                auth_command: None,
                extra_headers: BTreeMap::new(),
                wire_hints: ox_core::config::ProviderWireHints::default(),
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                proxy_url: None,
                proxy_url_file: None,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            },
        );

        let mut models = BTreeMap::new();
        models.insert(
            "primary".to_owned(),
            ModelConfig {
                provider: "test-provider".to_owned(),
                model: TEST_MODEL.to_owned(),
                extends: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: primary_default_effort,
                pricing: None,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
            },
        );
        models.insert(
            "plain".to_owned(),
            ModelConfig {
                provider: "test-provider".to_owned(),
                model: TEST_MODEL_ALT.to_owned(),
                extends: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
            },
        );

        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: Some("Primary Test".to_owned()),
            context_window: Some(128_000),
            max_output_tokens: Some(16_384),
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ox_core::subagent::ModelResolution::Inherited,
        };
        Arc::new(ConfigModelResolver::new(
            wire,
            Some("test-provider".to_owned()),
            default_target,
            providers,
            models,
            BTreeMap::new(),
            catalog,
        ))
    }
}
