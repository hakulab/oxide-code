//! Startup handshake and session initialization for [`super::DaemonRunnerHost`].

use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow};
use ox_core::client::ReasoningEffort;
use ox_core::permissions::SessionMode;
use ox_daemon::{DaemonAttachMode, DaemonClient, SessionForkParams};
use serde_json::{Value, json};

use super::translate::{DaemonConfigUpdate, EffortUpdate, parse_config_options};
use super::{ACP_CONFIG_ID_MODEL, ACP_CONFIG_ID_THOUGHT_LEVEL, DaemonSessionStartup};

#[derive(Default)]
pub(super) enum StartupReplay {
    #[default]
    None,
    Expected {
        replayed_from_snapshot: bool,
        is_busy: bool,
    },
}

#[derive(Default)]
pub(super) struct StartupSessionState {
    pub(super) session_id: Option<String>,
    pub(super) read_only: bool,
    pub(super) config: DaemonConfigUpdate,
    pub(super) replay: StartupReplay,
}

pub(super) fn session_new_params(cwd: &str, untrusted: bool) -> Value {
    let mut params = json!({ "cwd": cwd });
    if untrusted {
        params["untrusted"] = Value::Bool(true);
    }
    params
}

pub(super) fn session_load_params(session_id: &str, cwd: &str, untrusted: bool) -> Value {
    let mut params = json!({ "sessionId": session_id, "cwd": cwd });
    if untrusted {
        params["untrusted"] = Value::Bool(true);
    }
    params
}

pub(super) async fn perform_startup_session(
    client: &mut DaemonClient,
    startup: DaemonSessionStartup,
    cwd_str: &str,
    untrusted: bool,
) -> Result<StartupSessionState> {
    let mut state = StartupSessionState::default();
    match startup {
        DaemonSessionStartup::New => {
            create_new_daemon_session(client, cwd_str, untrusted, &mut state).await?;
        }
        DaemonSessionStartup::Attach { session_id, mode } => {
            state.read_only = mode == DaemonAttachMode::Observer;
            let attached = client
                .attach(&session_id, mode, None)
                .await
                .with_context(|| format!("failed to attach to daemon session {session_id}"))?;
            state.session_id = Some(attached.session_id.clone());
            state.replay = StartupReplay::Expected {
                replayed_from_snapshot: attached.replayed_from == "snapshot",
                is_busy: attached.state != "idle",
            };
            state.config.merge(extract_modes_and_config(
                Some(&attached.modes),
                Some(&attached.config_options),
            ));
        }
        DaemonSessionStartup::Resume(session_id) => {
            attach_or_load_into(client, &session_id, cwd_str, untrusted, &mut state).await?;
        }
        DaemonSessionStartup::Continue => {
            if let Some(latest_id) = latest_session_id(client, cwd_str).await? {
                attach_or_load_into(client, &latest_id, cwd_str, untrusted, &mut state).await?;
            } else {
                create_new_daemon_session(client, cwd_str, untrusted, &mut state).await?;
            }
        }
        DaemonSessionStartup::Fork(target_id) => {
            let source_id = match target_id {
                Some(id) => id,
                None => latest_session_id(client, cwd_str)
                    .await?
                    .ok_or_else(|| anyhow!("no prior session found for {cwd_str} to fork"))?,
            };
            let forked = client
                .session_fork(SessionForkParams {
                    session_id: source_id,
                    cwd: Some(PathBuf::from(cwd_str)),
                    mcp_servers: None,
                    read_only: false,
                    untrusted,
                })
                .await
                .context("daemon session/fork failed")?;
            state.session_id = Some(forked.session_id);
            state.config.merge(extract_modes_and_config(
                Some(&forked.modes),
                Some(&forked.config_options),
            ));
        }
        DaemonSessionStartup::Pick => {}
    }
    Ok(state)
}

pub(super) async fn apply_initial_session_options(
    client: &mut DaemonClient,
    sid: &str,
    initial_model: Option<String>,
    initial_effort: Option<ReasoningEffort>,
    initial_mode: Option<SessionMode>,
    state: &mut StartupSessionState,
) -> Result<()> {
    if let Some(model) = initial_model {
        let res = client
            .call(
                "session/set_config_option",
                json!({ "sessionId": sid, "configId": ACP_CONFIG_ID_MODEL, "value": model }),
            )
            .await
            .with_context(|| format!("failed to select model `{model}`"))?;
        let extracted = extract_modes_and_config_from_value(&res);
        let has_model = extracted.model.is_some();
        state.config.merge(extracted);
        if !has_model {
            state.config.model = Some(model);
        }
    }
    if let Some(effort) = initial_effort {
        let val = serde_json::to_value(effort)
            .with_context(|| format!("failed to serialize reasoning effort `{effort}`"))?;
        let res = client
            .call(
                "session/set_config_option",
                json!({ "sessionId": sid, "configId": ACP_CONFIG_ID_THOUGHT_LEVEL, "value": val }),
            )
            .await
            .with_context(|| format!("failed to set reasoning effort `{effort}`"))?;
        let extracted = extract_modes_and_config_from_value(&res);
        let has_effort = extracted.effort != EffortUpdate::Unchanged;
        state.config.merge(extracted);
        if !has_effort {
            state.config.effort = EffortUpdate::Set(effort);
        }
    }
    if let Some(mode) = initial_mode {
        let mode_str = mode.as_str();
        _ = client
            .call(
                "session/set_mode",
                json!({ "sessionId": sid, "modeId": mode_str }),
            )
            .await
            .with_context(|| format!("failed to set session mode `{mode_str}`"))?;
        state.config.mode = Some(mode);
    }
    Ok(())
}

pub(super) fn extract_modes_and_config_from_value(res: &Value) -> DaemonConfigUpdate {
    extract_modes_and_config(res.get("modes"), res.get("configOptions"))
}

pub(super) fn extract_modes_and_config(
    modes_val: Option<&Value>,
    config_options: Option<&Value>,
) -> DaemonConfigUpdate {
    let mut extracted = DaemonConfigUpdate::default();
    if let Some(modes) = modes_val {
        if let Some(mode_id) = modes.get("currentModeId").and_then(Value::as_str) {
            extracted.mode = mode_id.parse::<SessionMode>().ok();
        }
        if let Some(available) = modes.get("availableModes").and_then(Value::as_array) {
            extracted.has_permission_classifier = Some(available.iter().any(|entry| {
                entry.get("id").and_then(Value::as_str) == Some(SessionMode::Auto.as_str())
            }));
        }
    }
    if let Some(opts) = config_options.and_then(Value::as_array) {
        let parsed = parse_config_options(opts);
        extracted.model = parsed.model;
        extracted.model_options = parsed.model_options;
        extracted.effort = parsed.effort;
        if extracted.mode.is_none() {
            extracted.mode = parsed.mode;
        }
        if extracted.has_permission_classifier.is_none() {
            extracted.has_permission_classifier = parsed.has_permission_classifier;
        }
    }
    extracted
}

async fn create_new_daemon_session(
    client: &mut DaemonClient,
    cwd_str: &str,
    untrusted: bool,
    state: &mut StartupSessionState,
) -> Result<()> {
    let res = client
        .call("session/new", session_new_params(cwd_str, untrusted))
        .await
        .context("daemon session/new failed")?;
    state.session_id = res
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    state
        .config
        .merge(extract_modes_and_config_from_value(&res));
    Ok(())
}

async fn attach_or_load_into(
    client: &mut DaemonClient,
    session_id: &str,
    cwd_str: &str,
    untrusted: bool,
    state: &mut StartupSessionState,
) -> Result<()> {
    let attached = try_attach_or_load(client, session_id, cwd_str, untrusted).await?;
    state.session_id = Some(session_id.to_owned());
    state.replay = StartupReplay::Expected {
        replayed_from_snapshot: attached.replayed_from_snapshot,
        is_busy: attached.is_busy,
    };
    state.config.merge(attached.config);
    Ok(())
}

struct AttachOrLoadOutcome {
    replayed_from_snapshot: bool,
    is_busy: bool,
    config: DaemonConfigUpdate,
}

async fn try_attach_or_load(
    client: &mut DaemonClient,
    session_id: &str,
    cwd: &str,
    untrusted: bool,
) -> Result<AttachOrLoadOutcome> {
    if !untrusted
        && let Ok(attached) = client
            .attach(session_id, DaemonAttachMode::Interactive, None)
            .await
    {
        let config =
            extract_modes_and_config(Some(&attached.modes), Some(&attached.config_options));
        return Ok(AttachOrLoadOutcome {
            replayed_from_snapshot: attached.replayed_from == "snapshot",
            is_busy: attached.state != "idle",
            config,
        });
    }

    let res = client
        .call(
            "session/load",
            session_load_params(session_id, cwd, untrusted),
        )
        .await
        .with_context(|| format!("failed to load daemon session {session_id}"))?;
    let config = extract_modes_and_config_from_value(&res);
    Ok(AttachOrLoadOutcome {
        replayed_from_snapshot: true,
        is_busy: false,
        config,
    })
}

async fn latest_session_id(client: &mut DaemonClient, cwd: &str) -> Result<Option<String>> {
    if let Ok(live) = client.list_sessions(Some(PathBuf::from(cwd))).await
        && let Some(first) = live.sessions.first()
    {
        return Ok(Some(first.session_id.clone()));
    }
    let res = client.call("session/list", json!({ "cwd": cwd })).await?;
    Ok(res
        .get("sessions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|s| s.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}
