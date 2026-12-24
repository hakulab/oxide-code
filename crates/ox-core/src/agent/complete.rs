//! Standalone, cache-safe `host/complete` execution for [`Agent`] and plugin host callbacks.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use ox_protocol::plugin::{HostCompleteParams, HostCompleteResult};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::Agent;
use crate::cancelled_or_pending;
use crate::client::{Request, ResponseEvent, Wire};
use crate::message::Message;
use crate::subagent::{
    ModelResolution, ModelResolver, SpawnError, format_raw_model_fallback_error,
    log_raw_model_fallback,
};

/// Errors produced while resolving or executing a `host/complete` request.
#[derive(Debug, Error)]
pub enum HostCompleteError {
    /// Caller supplied invalid or mutually exclusive parameters (or an unknown profile / provider).
    #[error("{0}")]
    InvalidParams(String),
    /// Provider request or streaming failed.
    #[error("{0}")]
    Internal(String),
    /// Caller cancelled the completion before it finished.
    #[error("completion cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompleteStage {
    Connect,
    FirstToken,
    Streaming,
}

impl CompleteStage {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::FirstToken => "first_token",
            Self::Streaming => "streaming",
        }
    }
}

struct ResolvedCompleteTarget {
    wire: Arc<dyn Wire>,
    req: Request,
    provider: Option<String>,
    resolution: ModelResolution,
    available_keys: Vec<(String, String)>,
    timeout_ms: Option<u64>,
}

enum CompleteSelectOutcome {
    Finished(Result<HostCompleteResult, HostCompleteError>),
    Cancelled,
    TimedOut,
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
            self.config.provider.as_deref(),
            params,
            resolver,
        );
        async move {
            let target = match target {
                Ok(target) => target,
                Err(err) => return Some(Err(err.to_string())),
            };
            match execute_complete_request(target, Some(cancel)).await {
                Ok(result) => Some(Ok(result)),
                Err(HostCompleteError::Cancelled) => None,
                Err(err) => Some(Err(err.to_string())),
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
    run_host_complete_cancellable(default_wire, default_model, params, resolver, None).await
}

/// Resolves and executes a standalone, cancellable `host/complete` request against
/// `default_wire` / `default_model` (or `resolver` when `profile`, `model`, or `reasoning_effort`
/// is set).
///
/// Enforces `params.timeout_ms` when positive and aborts the upstream stream when either the
/// deadline elapses or `cancel` fires.
pub async fn run_host_complete_cancellable(
    default_wire: Arc<dyn Wire>,
    default_model: &str,
    params: &HostCompleteParams,
    resolver: Option<&dyn ModelResolver>,
    cancel: Option<CancellationToken>,
) -> Result<HostCompleteResult, HostCompleteError> {
    let target = resolve_complete_target(default_wire, default_model, None, params, resolver)?;
    execute_complete_request(target, cancel).await
}

fn resolve_complete_target(
    default_wire: Arc<dyn Wire>,
    default_model: &str,
    default_provider: Option<&str>,
    params: &HostCompleteParams,
    resolver: Option<&dyn ModelResolver>,
) -> Result<ResolvedCompleteTarget, HostCompleteError> {
    if params.profile.is_some() && params.model.is_some() {
        return Err(HostCompleteError::InvalidParams(
            "cannot specify both `profile` and `model` in `host/complete`".to_owned(),
        ));
    }

    let has_target = params.profile.is_some() || params.model.is_some();
    let (wire, model, provider, max_output_tokens, reasoning_effort, resolution, available_keys) =
        if let Some(resolver) = resolver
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
            let available_keys = fallback_available_keys(resolver, &target.resolution);
            (
                target.wire,
                target.model,
                target.provider,
                max_output_tokens,
                target.reasoning_effort,
                target.resolution,
                available_keys,
            )
        } else if let Some(profile) = params.profile.as_deref() {
            return Err(HostCompleteError::InvalidParams(format!(
                "unknown profile `{profile}`"
            )));
        } else if let Some(target) = resolver.and_then(|res| res.resolve(None, None, None).ok()) {
            (
                target.wire,
                target.model,
                target
                    .provider
                    .or_else(|| default_provider.map(str::to_owned)),
                params.max_tokens,
                params.reasoning_effort,
                target.resolution,
                Vec::new(),
            )
        } else {
            let resolution =
                params
                    .model
                    .as_deref()
                    .map_or(ModelResolution::Inherited, |requested| {
                        ModelResolution::RawFallback {
                            requested: requested.to_owned(),
                            session_provider_alias: None,
                            matching_configured_keys: Vec::new(),
                        }
                    });
            (
                default_wire,
                params
                    .model
                    .clone()
                    .unwrap_or_else(|| default_model.to_owned()),
                default_provider.map(str::to_owned),
                params.max_tokens,
                params.reasoning_effort,
                resolution,
                Vec::new(),
            )
        };

    log_raw_model_fallback(&resolution, provider.as_deref(), "host/complete");

    let req = Request {
        model,
        system: params.system.clone(),
        messages: vec![Message::user(params.prompt.clone())],
        tools: Vec::new(),
        max_output_tokens,
        reasoning_effort,
    };
    Ok(ResolvedCompleteTarget {
        wire,
        req,
        provider,
        resolution,
        available_keys,
        timeout_ms: params.timeout_ms.filter(|&ms| ms > 0),
    })
}

fn fallback_available_keys(
    resolver: &dyn ModelResolver,
    resolution: &ModelResolution,
) -> Vec<(String, String)> {
    match resolution {
        ModelResolution::RawFallback {
            matching_configured_keys,
            ..
        } if matching_configured_keys.is_empty() => resolver.configured_model_keys(),
        _ => Vec::new(),
    }
}

async fn execute_complete_request(
    target: ResolvedCompleteTarget,
    cancel: Option<CancellationToken>,
) -> Result<HostCompleteResult, HostCompleteError> {
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Err(HostCompleteError::Cancelled);
    }

    let started = tokio::time::Instant::now();
    let model = target.req.model.clone();
    let provider = target
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("unknown")
        .to_owned();
    let budget_ms = target.timeout_ms;
    let mut stage = CompleteStage::Connect;

    let outcome = {
        let run = execute_complete_stream(target, &mut stage);
        let timeout = sleep_or_pending(budget_ms.map(Duration::from_millis));
        tokio::pin!(run);
        tokio::pin!(timeout);
        tokio::select! {
            biased;
            () = cancelled_or_pending(cancel.as_ref()) => CompleteSelectOutcome::Cancelled,
            res = &mut run => CompleteSelectOutcome::Finished(res),
            () = &mut timeout => CompleteSelectOutcome::TimedOut,
        }
    };

    match outcome {
        CompleteSelectOutcome::Finished(res) => res,
        CompleteSelectOutcome::Cancelled => Err(HostCompleteError::Cancelled),
        CompleteSelectOutcome::TimedOut => {
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let budget_ms = budget_ms.unwrap_or(0);
            let stage_name = stage.as_str();
            Err(HostCompleteError::Internal(format!(
                "completion timed out after {elapsed_ms}ms (budget={budget_ms}ms, stage={stage_name}, model={model}, provider={provider}, retryable=true)"
            )))
        }
    }
}

async fn execute_complete_stream(
    target: ResolvedCompleteTarget,
    stage: &mut CompleteStage,
) -> Result<HostCompleteResult, HostCompleteError> {
    let ResolvedCompleteTarget {
        wire,
        req,
        provider,
        resolution,
        available_keys,
        ..
    } = target;
    let model = req.model.clone();
    let provider_wire = provider
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let provider_label = provider_wire.unwrap_or("unknown");

    *stage = CompleteStage::Connect;
    let mut stream = wire.stream(req).await.map_err(|err| {
        let stage_name = stage.as_str();
        let base = format!(
            "completion request failed: {err} (stage={stage_name}, model={model}, provider={provider_label})"
        );
        HostCompleteError::Internal(format_raw_model_fallback_error(
            &base,
            &resolution,
            provider_wire,
            &available_keys,
        ))
    })?;

    *stage = CompleteStage::FirstToken;
    let mut content = String::new();
    let mut stop_reason = None;
    while let Some(event) = stream.next().await {
        let event = event.map_err(|err| {
            let stage_name = stage.as_str();
            let base = format!(
                "completion stream failed: {err} (stage={stage_name}, model={model}, provider={provider_label})"
            );
            let msg = if *stage == CompleteStage::FirstToken {
                format_raw_model_fallback_error(&base, &resolution, provider_wire, &available_keys)
            } else {
                base
            };
            HostCompleteError::Internal(msg)
        })?;
        match event {
            ResponseEvent::TextDelta(delta) => {
                *stage = CompleteStage::Streaming;
                content.push_str(&delta);
            }
            ResponseEvent::ReasoningDelta { .. } | ResponseEvent::RedactedReasoning(_) => {
                *stage = CompleteStage::Streaming;
            }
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

async fn sleep_or_pending(duration: Option<Duration>) {
    match duration {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};

    use async_trait::async_trait;
    use futures_util::Stream;
    use ox_protocol::plugin::HostCompleteParams;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::{HostCompleteError, run_host_complete_cancellable};
    use crate::agent::{Agent, AgentConfig};
    use crate::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Wire};
    use crate::subagent::{ModelResolution, ModelResolver, ResolvedModelTarget, SpawnError};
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
            timeout_ms: None,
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
            timeout_ms: None,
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
                    timeout_ms: None,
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
        let cases = [
            (
                "end_turn",
                "finished",
                Some(StopReason::EndTurn),
                Some("end_turn"),
            ),
            (
                "max_tokens",
                "cut off",
                Some(StopReason::MaxTokens),
                Some("max_tokens"),
            ),
            (
                "tool_use",
                "tool call",
                Some(StopReason::ToolUse),
                Some("tool_use"),
            ),
            (
                "stop_sequence",
                "stopped",
                Some(StopReason::StopSequence),
                Some("stop_sequence"),
            ),
            (
                "other",
                "filtered",
                Some(StopReason::Other("content_filter".into())),
                Some("content_filter"),
            ),
            (
                "empty other",
                "empty other",
                Some(StopReason::Other(String::new())),
                None,
            ),
            (
                "whitespace other",
                "blank other",
                Some(StopReason::Other("   ".into())),
                None,
            ),
            ("omitted done", "no done event", None, None),
        ];
        let responses = cases
            .iter()
            .map(|(_, text, stop_reason, _)| {
                let mut events = vec![Ok(ResponseEvent::TextDelta((*text).into()))];
                if let Some(reason) = stop_reason {
                    events.push(Ok(ResponseEvent::Done(reason.clone())));
                }
                Ok(events)
            })
            .collect();
        let wire = Arc::new(ScriptedWire::new(responses));
        let agent = test_agent(Arc::clone(&wire));
        let params = HostCompleteParams {
            prompt: "Classify".into(),
            system: None,
            profile: None,
            model: None,
            reasoning_effort: None,
            max_tokens: Some(64),
            session_id: None,
            timeout_ms: None,
        };

        for (label, expected_content, _, expected_reason) in cases {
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

    enum HangingMode {
        Connect,
        FirstToken,
        Streaming,
    }

    struct DropFlagStream {
        first_event: Option<Result<ResponseEvent, ClientError>>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for DropFlagStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl Stream for DropFlagStream {
        type Item = Result<ResponseEvent, ClientError>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if let Some(item) = self.first_event.take() {
                Poll::Ready(Some(item))
            } else {
                Poll::Pending
            }
        }
    }

    struct HangingWire {
        mode: HangingMode,
        dropped: Arc<AtomicBool>,
        started: Arc<Notify>,
    }

    #[async_trait]
    impl Wire for HangingWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            self.started.notify_one();
            match self.mode {
                HangingMode::Connect => std::future::pending().await,
                HangingMode::FirstToken => Ok(Box::pin(DropFlagStream {
                    first_event: None,
                    dropped: Arc::clone(&self.dropped),
                })),
                HangingMode::Streaming => Ok(Box::pin(DropFlagStream {
                    first_event: Some(Ok(ResponseEvent::TextDelta("partial".into()))),
                    dropped: Arc::clone(&self.dropped),
                })),
            }
        }
    }

    struct FixedProviderResolver {
        wire: Arc<dyn Wire>,
        model: String,
        provider: String,
    }

    impl ModelResolver for FixedProviderResolver {
        fn resolve(
            &self,
            _profile: Option<&str>,
            _model: Option<&str>,
            _reasoning_effort: Option<crate::client::ReasoningEffort>,
        ) -> Result<ResolvedModelTarget, SpawnError> {
            Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.wire),
                model: self.model.clone(),
                provider: Some(self.provider.clone()),
                pricing: None,
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                catalog_model: None,
                resolution: ModelResolution::Inherited,
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn run_host_complete_reports_timeout_stage_and_drops_stream() {
        for (mode, expected_stage, expect_stream_drop) in [
            (HangingMode::Connect, "stage=connect", false),
            (HangingMode::FirstToken, "stage=first_token", true),
            (HangingMode::Streaming, "stage=streaming", true),
        ] {
            let dropped = Arc::new(AtomicBool::new(false));
            let wire: Arc<dyn Wire> = Arc::new(HangingWire {
                mode,
                dropped: Arc::clone(&dropped),
                started: Arc::new(Notify::new()),
            });
            let resolver = FixedProviderResolver {
                wire: Arc::clone(&wire),
                model: TEST_MODEL.into(),
                provider: "anthropic".into(),
            };
            let params = HostCompleteParams {
                prompt: "Classify".into(),
                system: None,
                profile: None,
                model: None,
                reasoning_effort: None,
                max_tokens: Some(64),
                session_id: None,
                timeout_ms: Some(40),
            };

            let err = run_host_complete_cancellable(
                Arc::clone(&wire),
                TEST_MODEL,
                &params,
                Some(&resolver),
                None,
            )
            .await
            .expect_err("hanging completion should time out");
            let msg = err.to_string();
            assert!(msg.contains("completion timed out after"), "got: {msg}");
            assert!(msg.contains("budget=40ms"), "got: {msg}");
            assert!(msg.contains(expected_stage), "got: {msg}");
            assert!(msg.contains(&format!("model={TEST_MODEL}")), "got: {msg}");
            assert!(msg.contains("provider=anthropic"), "got: {msg}");
            assert!(msg.contains("retryable=true"), "got: {msg}");
            assert_eq!(
                dropped.load(Ordering::SeqCst),
                expect_stream_drop,
                "stage `{expected_stage}`"
            );
        }
    }

    #[tokio::test]
    async fn run_host_complete_cancellable_aborts_and_drops_in_flight_stream() {
        let dropped = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Notify::new());
        let wire: Arc<dyn Wire> = Arc::new(HangingWire {
            mode: HangingMode::FirstToken,
            dropped: Arc::clone(&dropped),
            started: Arc::clone(&started),
        });
        let cancel = CancellationToken::new();
        let params = HostCompleteParams {
            prompt: "Classify".into(),
            system: None,
            profile: None,
            model: None,
            reasoning_effort: None,
            max_tokens: None,
            session_id: None,
            timeout_ms: Some(5_000),
        };

        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            run_host_complete_cancellable(wire, TEST_MODEL, &params, None, Some(task_cancel)).await
        });

        started.notified().await;
        cancel.cancel();

        let result = task.await.expect("join completion task");
        assert!(
            matches!(result, Err(HostCompleteError::Cancelled)),
            "expected Cancelled, got {result:?}"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "in-flight stream should be dropped on cancel"
        );
    }

    struct ResolutionResolver {
        wire: Arc<dyn Wire>,
        model: String,
        provider: Option<String>,
        resolution: ModelResolution,
        configured_keys: Vec<(String, String)>,
    }

    impl ModelResolver for ResolutionResolver {
        fn resolve(
            &self,
            _profile: Option<&str>,
            _model: Option<&str>,
            _reasoning_effort: Option<crate::client::ReasoningEffort>,
        ) -> Result<ResolvedModelTarget, SpawnError> {
            Ok(ResolvedModelTarget {
                wire: Arc::clone(&self.wire),
                model: self.model.clone(),
                provider: self.provider.clone(),
                pricing: None,
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                catalog_model: None,
                resolution: self.resolution.clone(),
            })
        }

        fn configured_model_keys(&self) -> Vec<(String, String)> {
            self.configured_keys.clone()
        }
    }

    #[tokio::test]
    async fn run_host_complete_annotates_raw_fallback_errors_with_configured_key_guidance() {
        let matching_wire: Arc<dyn Wire> =
            Arc::new(ScriptedWire::new(vec![Err(ClientError::HttpStatus {
                status: 400,
                body: "unknown model: raw-fast-wire-id".into(),
            })]));
        let matching_resolver = ResolutionResolver {
            wire: Arc::clone(&matching_wire),
            model: "raw-fast-wire-id".into(),
            provider: Some("openai_responses".into()),
            resolution: ModelResolution::RawFallback {
                requested: "raw-fast-wire-id".into(),
                session_provider_alias: Some("openai".into()),
                matching_configured_keys: vec![("fast".into(), "google".into())],
            },
            configured_keys: vec![("main".into(), "openai".into())],
        };
        let params = raw_complete_params("raw-fast-wire-id");

        let matching_err = run_host_complete_cancellable(
            Arc::clone(&matching_wire),
            TEST_MODEL,
            &params,
            Some(&matching_resolver),
            None,
        )
        .await
        .expect_err("raw fallback wire error should fail")
        .to_string();
        assert!(
            matching_err.contains("`raw-fast-wire-id` is not a configured `[models.<key>]` alias"),
            "got: {matching_err}"
        );
        assert!(
            matching_err.contains("provider `openai` (wire: openai_responses)"),
            "got: {matching_err}"
        );
        assert!(
            matching_err
                .contains("Configured model keys for this wire ID: `fast` (provider: google)"),
            "got: {matching_err}"
        );

        let fallback_wire: Arc<dyn Wire> =
            Arc::new(ScriptedWire::new(vec![Err(ClientError::HttpStatus {
                status: 400,
                body: "unknown model: custom-raw-id".into(),
            })]));
        let fallback_resolver = ResolutionResolver {
            wire: Arc::clone(&fallback_wire),
            model: "custom-raw-id".into(),
            provider: Some("openai_responses".into()),
            resolution: ModelResolution::RawFallback {
                requested: "custom-raw-id".into(),
                session_provider_alias: Some("openai".into()),
                matching_configured_keys: Vec::new(),
            },
            configured_keys: vec![
                ("fast".into(), "google".into()),
                ("main".into(), "openai".into()),
            ],
        };
        let fallback_err = run_host_complete_cancellable(
            Arc::clone(&fallback_wire),
            TEST_MODEL,
            &raw_complete_params("custom-raw-id"),
            Some(&fallback_resolver),
            None,
        )
        .await
        .expect_err("unmatched raw fallback wire error should fail")
        .to_string();
        assert!(
            fallback_err.contains(
                "Available configured model keys: `fast` (provider: google), `main` (provider: openai)."
            ),
            "got: {fallback_err}"
        );
    }

    #[tokio::test]
    async fn run_host_complete_annotates_first_token_stream_error_but_not_mid_stream_error() {
        let stream_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::new(vec![
            Ok(vec![Err(ClientError::HttpStatus {
                status: 400,
                body: "bad model on first event".into(),
            })]),
            Ok(vec![
                Ok(ResponseEvent::TextDelta("partial".into())),
                Err(ClientError::HttpStatus {
                    status: 500,
                    body: "upstream reset mid-stream".into(),
                }),
            ]),
        ]));
        let stream_resolver = ResolutionResolver {
            wire: Arc::clone(&stream_wire),
            model: "raw-fast-wire-id".into(),
            provider: Some("openai_responses".into()),
            resolution: ModelResolution::RawFallback {
                requested: "raw-fast-wire-id".into(),
                session_provider_alias: Some("openai".into()),
                matching_configured_keys: vec![("fast".into(), "google".into())],
            },
            configured_keys: Vec::new(),
        };
        let params = raw_complete_params("raw-fast-wire-id");

        let first_token_err = run_host_complete_cancellable(
            Arc::clone(&stream_wire),
            TEST_MODEL,
            &params,
            Some(&stream_resolver),
            None,
        )
        .await
        .expect_err("first-token stream error should fail")
        .to_string();
        assert!(
            first_token_err.contains("is not a configured `[models.<key>]` alias"),
            "first-token error should include raw-fallback note: {first_token_err}"
        );

        let mid_stream_err = run_host_complete_cancellable(
            Arc::clone(&stream_wire),
            TEST_MODEL,
            &params,
            Some(&stream_resolver),
            None,
        )
        .await
        .expect_err("mid-stream error should fail")
        .to_string();
        assert!(
            !mid_stream_err.contains("is not a configured `[models.<key>]` alias"),
            "mid-stream error after tokens arrived should not include raw-fallback note: {mid_stream_err}"
        );
    }

    fn raw_complete_params(model: &str) -> HostCompleteParams {
        HostCompleteParams {
            prompt: "Classify".into(),
            system: None,
            profile: None,
            model: Some(model.into()),
            reasoning_effort: None,
            max_tokens: Some(64),
            session_id: None,
            timeout_ms: None,
        }
    }

    #[tokio::test]
    async fn run_host_complete_passes_through_non_fallback_errors_without_note() {
        for resolution in [
            ModelResolution::Inherited,
            ModelResolution::ConfiguredKey {
                key: "fast".into(),
                provider_alias: "google".into(),
            },
        ] {
            let wire: Arc<dyn Wire> =
                Arc::new(ScriptedWire::new(vec![Err(ClientError::HttpStatus {
                    status: 400,
                    body: "bad request".into(),
                })]));
            let resolver = ResolutionResolver {
                wire: Arc::clone(&wire),
                model: TEST_MODEL.into(),
                provider: Some("anthropic".into()),
                resolution,
                configured_keys: vec![("fast".into(), "google".into())],
            };
            let params = HostCompleteParams {
                prompt: "Classify".into(),
                system: None,
                profile: None,
                model: Some("fast".into()),
                reasoning_effort: None,
                max_tokens: Some(64),
                session_id: None,
                timeout_ms: None,
            };

            let err = run_host_complete_cancellable(
                Arc::clone(&wire),
                TEST_MODEL,
                &params,
                Some(&resolver),
                None,
            )
            .await
            .expect_err("wire error should fail")
            .to_string();
            assert!(err.contains("completion request failed"), "got: {err}");
            assert!(
                !err.contains("is not a configured `[models.<key>]` alias"),
                "non-fallback error should not include raw-fallback note: {err}"
            );
        }
    }
}
