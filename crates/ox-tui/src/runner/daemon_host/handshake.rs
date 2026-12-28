//! Startup handshake and session initialization for [`super::DaemonRunnerHost`].

use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow};
use ox_core::client::ReasoningEffort;
use ox_core::permissions::SessionMode;
use ox_daemon::{DaemonAttachMode, DaemonClient, SESSION_FORK_METHOD};
use serde_json::{Value, json};

use super::translate::{DaemonConfigUpdate, EffortUpdate, parse_config_options};
use super::{ACP_CONFIG_ID_MODEL, ACP_CONFIG_ID_THOUGHT_LEVEL, DaemonSessionStartup};
use crate::app::DaemonModelOption;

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
    pub(super) mode: Option<SessionMode>,
    pub(super) model: Option<String>,
    pub(super) model_options: Vec<DaemonModelOption>,
    pub(super) effort: Option<ReasoningEffort>,
    pub(super) replay: StartupReplay,
}

impl StartupSessionState {
    fn apply_extracted(&mut self, extracted: DaemonConfigUpdate) {
        if extracted.mode.is_some() {
            self.mode = extracted.mode;
        }
        if extracted.model.is_some() {
            self.model = extracted.model;
        }
        if !extracted.model_options.is_empty() {
            self.model_options = extracted.model_options;
        }
        extracted.effort.apply_to(&mut self.effort);
    }
}

pub(super) async fn perform_startup_session(
    client: &mut DaemonClient,
    startup: DaemonSessionStartup,
    cwd_str: &str,
) -> Result<StartupSessionState> {
    let mut state = StartupSessionState::default();
    match startup {
        DaemonSessionStartup::New => {
            create_new_daemon_session(client, cwd_str, &mut state).await?;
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
            state.apply_extracted(extract_modes_and_config(
                Some(&attached.modes),
                Some(&attached.config_options),
            ));
        }
        DaemonSessionStartup::Resume(session_id) => {
            attach_or_load_into(client, &session_id, cwd_str, &mut state).await?;
        }
        DaemonSessionStartup::Continue => {
            if let Some(latest_id) = latest_session_id(client, cwd_str).await? {
                attach_or_load_into(client, &latest_id, cwd_str, &mut state).await?;
            } else {
                create_new_daemon_session(client, cwd_str, &mut state).await?;
            }
        }
        DaemonSessionStartup::Fork(target_id) => {
            let source_id = match target_id {
                Some(id) => id,
                None => latest_session_id(client, cwd_str)
                    .await?
                    .ok_or_else(|| anyhow!("no prior session found for {cwd_str} to fork"))?,
            };
            let res = client
                .call(
                    SESSION_FORK_METHOD,
                    json!({ "sessionId": source_id, "cwd": cwd_str }),
                )
                .await
                .context("daemon session/fork failed")?;
            state.session_id = res
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            state.apply_extracted(extract_modes_and_config_from_value(&res));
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
        if extracted.model.is_some()
            || !extracted.model_options.is_empty()
            || extracted.effort != EffortUpdate::Unchanged
            || extracted.mode.is_some()
        {
            state.apply_extracted(extracted);
        } else {
            state.model = Some(model);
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
        if extracted.effort == EffortUpdate::Unchanged {
            state.effort = Some(effort);
        } else {
            state.apply_extracted(extracted);
        }
    }
    if let Some(mode) = initial_mode {
        _ = client
            .call(
                "session/set_mode",
                json!({ "sessionId": sid, "modeId": mode.as_str() }),
            )
            .await
            .with_context(|| format!("failed to set session mode `{}`", mode.as_str()))?;
        state.mode = Some(mode);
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
    if let Some(mode_id) = modes_val
        .and_then(|m| m.get("currentModeId"))
        .and_then(Value::as_str)
    {
        extracted.mode = mode_id.parse::<SessionMode>().ok();
    }
    if let Some(opts) = config_options.and_then(Value::as_array) {
        let parsed = parse_config_options(opts);
        extracted.model = parsed.model;
        extracted.model_options = parsed.model_options;
        extracted.effort = parsed.effort;
        if extracted.mode.is_none() {
            extracted.mode = parsed.mode;
        }
    }
    extracted
}

async fn create_new_daemon_session(
    client: &mut DaemonClient,
    cwd_str: &str,
    state: &mut StartupSessionState,
) -> Result<()> {
    let res = client
        .call("session/new", json!({ "cwd": cwd_str }))
        .await
        .context("daemon session/new failed")?;
    state.session_id = res
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    state.apply_extracted(extract_modes_and_config_from_value(&res));
    Ok(())
}

async fn attach_or_load_into(
    client: &mut DaemonClient,
    session_id: &str,
    cwd_str: &str,
    state: &mut StartupSessionState,
) -> Result<()> {
    let attached = try_attach_or_load(client, session_id, cwd_str).await?;
    state.session_id = Some(session_id.to_owned());
    state.replay = StartupReplay::Expected {
        replayed_from_snapshot: attached.replayed_from_snapshot,
        is_busy: attached.is_busy,
    };
    state.apply_extracted(attached.config);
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
) -> Result<AttachOrLoadOutcome> {
    if let Ok(attached) = client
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
            json!({ "sessionId": session_id, "cwd": cwd }),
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
