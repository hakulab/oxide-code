//! Standalone, cache-safe `host/complete` execution for [`Agent`] and plugin host callbacks.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use ox_protocol::plugin::{HostCompleteParams, HostCompleteResult};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::Agent;
use crate::cancelled_or_pending;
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
    let (wire, model, provider, max_output_tokens, reasoning_effort) = if let Some(resolver) =
        resolver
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
            target.provider,
            max_output_tokens,
            target.reasoning_effort,
        )
    } else if let Some(profile) = params.profile.as_deref() {
        return Err(HostCompleteError::InvalidParams(format!(
            "unknown profile `{profile}`"
        )));
    } else {
        let provider = default_provider.map(str::to_owned).or_else(|| {
            resolver
                .and_then(|res| res.resolve(None, None, None).ok())
                .and_then(|target| target.provider)
        });
        (
            default_wire,
            params
                .model
                .clone()
                .unwrap_or_else(|| default_model.to_owned()),
            provider,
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
    Ok(ResolvedCompleteTarget {
        wire,
        req,
        provider,
        timeout_ms: params.timeout_ms.filter(|&ms| ms > 0),
    })
}

async fn execute_complete_request(
    target: ResolvedCompleteTarget,
    cancel: Option<CancellationToken>,
) -> Result<HostCompleteResult, HostCompleteError> {
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Err(HostCompleteError::Cancelled);
    }

    let started = Instant::now();
    let model = target.req.model.clone();
    let provider = target
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("unknown");
    let budget_ms = target.timeout_ms;
    let mut stage = CompleteStage::Connect;

    let outcome = {
        let run = execute_complete_stream(target.wire, target.req, &mut stage, &model, provider);
        tokio::pin!(run);

        match budget_ms {
            Some(ms) => {
                let timed = tokio::time::timeout(Duration::from_millis(ms), &mut run);
                tokio::pin!(timed);
                tokio::select! {
                    biased;
                    () = cancelled_or_pending(cancel.as_ref()) => CompleteSelectOutcome::Cancelled,
                    res = &mut timed => match res {
                        Ok(inner) => CompleteSelectOutcome::Finished(inner),
                        Err(_) => CompleteSelectOutcome::TimedOut,
                    },
                }
            }
            None => {
                tokio::select! {
                    biased;
                    () = cancelled_or_pending(cancel.as_ref()) => CompleteSelectOutcome::Cancelled,
                    res = &mut run => CompleteSelectOutcome::Finished(res),
                }
            }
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
    wire: Arc<dyn Wire>,
    req: Request,
    stage: &mut CompleteStage,
    model: &str,
    provider: &str,
) -> Result<HostCompleteResult, HostCompleteError> {
    *stage = CompleteStage::Connect;
    let mut stream = wire.stream(req).await.map_err(|err| {
        let stage_name = stage.as_str();
        HostCompleteError::Internal(format!(
            "completion request failed: {err} (stage={stage_name}, model={model}, provider={provider})"
        ))
    })?;

    *stage = CompleteStage::FirstToken;
    let mut content = String::new();
    let mut stop_reason = None;
    while let Some(event) = stream.next().await {
        let event = event.map_err(|err| {
            let stage_name = stage.as_str();
            HostCompleteError::Internal(format!(
                "completion stream failed: {err} (stage={stage_name}, model={model}, provider={provider})"
            ))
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
    use crate::subagent::{ModelResolver, ResolvedModelTarget, SpawnError};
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
        drop_notify: Arc<Notify>,
    }

    impl Drop for DropFlagStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
            self.drop_notify.notify_waiters();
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
        drop_notify: Arc<Notify>,
        started: Arc<Notify>,
    }

    #[async_trait]
    impl Wire for HangingWire {
        async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
            self.started.notify_waiters();
            match self.mode {
                HangingMode::Connect => std::future::pending().await,
                HangingMode::FirstToken => Ok(Box::pin(DropFlagStream {
                    first_event: None,
                    dropped: Arc::clone(&self.dropped),
                    drop_notify: Arc::clone(&self.drop_notify),
                })),
                HangingMode::Streaming => Ok(Box::pin(DropFlagStream {
                    first_event: Some(Ok(ResponseEvent::TextDelta("partial".into()))),
                    dropped: Arc::clone(&self.dropped),
                    drop_notify: Arc::clone(&self.drop_notify),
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
            })
        }
    }

    #[tokio::test]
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
                drop_notify: Arc::new(Notify::new()),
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
        let drop_notify = Arc::new(Notify::new());
        let started = Arc::new(Notify::new());
        let wire: Arc<dyn Wire> = Arc::new(HangingWire {
            mode: HangingMode::FirstToken,
            dropped: Arc::clone(&dropped),
            drop_notify: Arc::clone(&drop_notify),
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
}
