//! Standalone, cache-safe `host/complete` execution for [`Agent`] and plugin host callbacks.

use std::future::Future;
use std::sync::Arc;

use futures_util::StreamExt as _;
use ox_protocol::plugin::{HostCompleteParams, HostCompleteResult};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::Agent;
use crate::client::{Request, ResponseEvent, Wire};
use crate::message::Message;
use crate::subagent::{ModelResolver, SpawnError};

/// Errors produced while resolving or executing a `host/complete` request.
#[derive(Debug, Error)]
pub enum HostCompleteError {
    /// Caller supplied invalid or mutually exclusive parameters (or an unknown profile / provider).
    #[error("{0}")]
    InvalidParams(String),
    /// Provider request or streaming failed.
    #[error("{0}")]
    Internal(String),
}

impl Agent {
    /// Runs a standalone, cancellable `host/complete` request without mutating conversation
    /// history or borrowing `self`, returning `None` when `cancel` fires first.
    pub fn complete_detached(
        &self,
        params: &HostCompleteParams,
        resolver: Option<&dyn ModelResolver>,
        cancel: CancellationToken,
    ) -> impl Future<Output = Option<Result<HostCompleteResult, String>>> + Send + 'static {
        let target = resolve_complete_target(
            Arc::clone(&self.runtime.wire),
            &self.config.model,
            params,
            resolver,
        );
        async move {
            let (wire, req) = match target {
                Ok(pair) => pair,
                Err(err) => return Some(Err(err.to_string())),
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                result = execute_complete_request(wire, req) => {
                    Some(result.map_err(|err| err.to_string()))
                }
            }
        }
    }
}

/// Resolves and executes a standalone `host/complete` request against `default_wire` /
/// `default_model` (or `resolver` when `profile`, `model`, or `reasoning_effort` is set).
pub async fn run_host_complete(
    default_wire: Arc<dyn Wire>,
    default_model: &str,
    params: &HostCompleteParams,
    resolver: Option<&dyn ModelResolver>,
) -> Result<HostCompleteResult, HostCompleteError> {
    let (wire, req) = resolve_complete_target(default_wire, default_model, params, resolver)?;
    execute_complete_request(wire, req).await
}

fn resolve_complete_target(
    default_wire: Arc<dyn Wire>,
    default_model: &str,
    params: &HostCompleteParams,
    resolver: Option<&dyn ModelResolver>,
) -> Result<(Arc<dyn Wire>, Request), HostCompleteError> {
    if params.profile.is_some() && params.model.is_some() {
        return Err(HostCompleteError::InvalidParams(
            "cannot specify both `profile` and `model` in `host/complete`".to_owned(),
        ));
    }

    let has_target = params.profile.is_some() || params.model.is_some();
    let (wire, model, max_output_tokens, reasoning_effort) = if let Some(resolver) = resolver
        && (has_target || params.reasoning_effort.is_some())
    {
        let target = resolver
            .resolve(
                params.profile.as_deref(),
                params.model.as_deref(),
                params.reasoning_effort,
            )
            .map_err(|err| match err {
                SpawnError::UnknownProfile(_) | SpawnError::UnknownProvider { .. } => {
                    HostCompleteError::InvalidParams(err.to_string())
                }
                other => HostCompleteError::Internal(other.to_string()),
            })?;
        let max_output_tokens = if has_target {
            params.max_tokens.or(target.max_output_tokens)
        } else {
            params.max_tokens
        };
        (
            target.wire,
            target.model,
            max_output_tokens,
            target.reasoning_effort,
        )
    } else if let Some(profile) = params.profile.as_deref() {
        return Err(HostCompleteError::InvalidParams(format!(
            "unknown profile `{profile}`"
        )));
    } else {
        (
            default_wire,
            params
                .model
                .clone()
                .unwrap_or_else(|| default_model.to_owned()),
            params.max_tokens,
            params.reasoning_effort,
        )
    };

    let req = Request {
        model,
        system: params.system.clone(),
        messages: vec![Message::user(params.prompt.clone())],
        tools: Vec::new(),
        max_output_tokens,
        reasoning_effort,
    };
    Ok((wire, req))
}

async fn execute_complete_request(
    wire: Arc<dyn Wire>,
    req: Request,
) -> Result<HostCompleteResult, HostCompleteError> {
    let mut stream = wire
        .stream(req)
        .await
        .map_err(|err| HostCompleteError::Internal(format!("completion request failed: {err}")))?;
    let mut content = String::new();
    let mut stop_reason = None;
    while let Some(event) = stream.next().await {
        let event = event.map_err(|err| {
            HostCompleteError::Internal(format!("completion stream failed: {err}"))
        })?;
        match event {
            ResponseEvent::TextDelta(delta) => content.push_str(&delta),
            ResponseEvent::Done(reason) => {
                let trimmed = reason.as_str().trim();
                stop_reason = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            }
            _ => {}
        }
    }
    Ok(HostCompleteResult {
        content,
        stop_reason,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ox_protocol::plugin::HostCompleteParams;
    use tokio_util::sync::CancellationToken;

    use crate::agent::{Agent, AgentConfig};
    use crate::client::{ResponseEvent, StopReason};
    use crate::test_support::{ScriptedWire, TEST_MODEL};
    use crate::tools::{ToolContext, ToolRegistry};

    fn test_agent(wire: Arc<ScriptedWire>) -> Agent {
        Agent::new(
            wire,
            Arc::new(ToolRegistry::new()),
            ToolContext::new("."),
            AgentConfig::new(TEST_MODEL),
        )
    }

    #[tokio::test]
    async fn complete_detached_streams_text_rejects_conflict_and_cancels() {
        let wire = Arc::new(ScriptedWire::new(vec![Ok(vec![
            Ok(ResponseEvent::TextDelta("- Goal: ".into())),
            Ok(ResponseEvent::TextDelta("keep cache intact".into())),
        ])]));
        let agent = test_agent(Arc::clone(&wire));
        let params = HostCompleteParams {
            prompt: "Summarize".into(),
            system: Some("Be brief".into()),
            profile: None,
            model: None,
            reasoning_effort: None,
            max_tokens: Some(128),
            session_id: None,
        };

        let res = agent
            .complete_detached(&params, None, CancellationToken::new())
            .await
            .expect("not cancelled")
            .expect("completion should succeed");
        assert_eq!(res.content, "- Goal: keep cache intact");

        let conflicting = HostCompleteParams {
            prompt: "Summarize".into(),
            system: None,
            profile: Some("fast".into()),
            model: Some(TEST_MODEL.into()),
            reasoning_effort: None,
            max_tokens: None,
            session_id: None,
        };
        let err = agent
            .complete_detached(&conflicting, None, CancellationToken::new())
            .await
            .expect("not cancelled")
            .expect_err("conflicting profile and model should fail");
        assert!(err.contains("cannot specify both"));

        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled = agent
            .complete_detached(
                &HostCompleteParams {
                    prompt: "Summarize".into(),
                    system: None,
                    profile: None,
                    model: None,
                    reasoning_effort: None,
                    max_tokens: None,
                    session_id: None,
                },
                None,
                cancel,
            )
            .await;
        assert!(
            cancelled.is_none(),
            "pre-cancelled token should return None"
        );
    }

    #[tokio::test]
    async fn complete_detached_preserves_stop_reason_variants_and_omitted_done() {
        let wire = Arc::new(ScriptedWire::new(vec![
            Ok(vec![
                Ok(ResponseEvent::TextDelta("finished".into())),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("cut off".into())),
                Ok(ResponseEvent::Done(StopReason::MaxTokens)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("tool call".into())),
                Ok(ResponseEvent::Done(StopReason::ToolUse)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("stopped".into())),
                Ok(ResponseEvent::Done(StopReason::StopSequence)),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("filtered".into())),
                Ok(ResponseEvent::Done(StopReason::Other(
                    "content_filter".into(),
                ))),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("empty other".into())),
                Ok(ResponseEvent::Done(StopReason::Other(String::new()))),
            ]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("blank other".into())),
                Ok(ResponseEvent::Done(StopReason::Other("   ".into()))),
            ]),
            Ok(vec![Ok(ResponseEvent::TextDelta("no done event".into()))]),
        ]));
        let agent = test_agent(Arc::clone(&wire));
        let params = HostCompleteParams {
            prompt: "Classify".into(),
            system: None,
            profile: None,
            model: None,
            reasoning_effort: None,
            max_tokens: Some(64),
            session_id: None,
        };

        for (label, expected_content, expected_reason) in [
            ("end_turn", "finished", Some("end_turn")),
            ("max_tokens", "cut off", Some("max_tokens")),
            ("tool_use", "tool call", Some("tool_use")),
            ("stop_sequence", "stopped", Some("stop_sequence")),
            ("other", "filtered", Some("content_filter")),
            ("empty other", "empty other", None),
            ("whitespace other", "blank other", None),
            ("omitted done", "no done event", None),
        ] {
            let res = agent
                .complete_detached(&params, None, CancellationToken::new())
                .await
                .expect("not cancelled")
                .expect("completion should succeed");
            assert_eq!(res.content, expected_content, "case `{label}`");
            assert_eq!(
                res.stop_reason.as_deref(),
                expected_reason,
                "case `{label}`"
            );
        }
    }
}
