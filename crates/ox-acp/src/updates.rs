//! Pure helpers for ACP rich `session/update` payloads and `session/prompt` response usage.

use std::path::{Path, PathBuf};

use ox_core::agent::AgentEvent;
use ox_core::client::Usage;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateState};
use ox_protocol::display::{DisplayBlock, ToolDisplay, sanitize_single_line};
use serde_json::{Value, json};

/// Rendered `content` and `locations` arrays for an ACP `tool_call_update` notification.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ToolResultUpdate {
    pub(crate) content: Vec<Value>,
    pub(crate) locations: Vec<Value>,
}

/// Extracts ACP `ToolCallLocation` entries from `arguments`, resolving paths against `workdir`.
#[must_use]
pub(crate) fn extract_tool_locations(arguments: &Value, workdir: &Path) -> Vec<Value> {
    let Some(raw_path) = extract_argument_path(arguments) else {
        return Vec::new();
    };
    let resolved = resolve_location_path(raw_path, workdir);
    let line = extract_positive_line(arguments);
    vec![build_location_value(&resolved, line)]
}

/// Builds an ACP `in_progress` `tool_call_update` payload carrying a live progress detail.
#[must_use]
pub(crate) fn build_tool_progress_update(
    call_id: &str,
    base_title: &str,
    detail: &str,
) -> Option<Value> {
    let clean = sanitize_single_line(detail)?;
    Some(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "title": format!("{base_title} ({clean})"),
        "status": "in_progress",
    }))
}

/// Builds rich `content` (`ToolCallContent::Diff` or text fallback) and `locations` for a
/// completed tool call.
#[must_use]
pub(crate) fn build_tool_result_updates(
    arguments: Option<&Value>,
    content: &str,
    is_error: bool,
    display: Option<Value>,
    workdir: &Path,
) -> ToolResultUpdate {
    let mut locations: Vec<(String, Option<u64>)> = Vec::new();
    if let Some(args) = arguments
        && let Some(raw_path) = extract_argument_path(args)
    {
        let resolved = resolve_location_path(raw_path, workdir);
        let line = extract_positive_line(args);
        merge_location(&mut locations, resolved, line);
    }

    let mut diff_blocks: Vec<Value> = Vec::new();
    if !is_error
        && let Some(raw_display) = display
        && let Ok(parsed) = ToolDisplay::from_value(raw_display)
    {
        let fallback_path = arguments.and_then(extract_argument_path);
        for block in parsed.blocks {
            let DisplayBlock::Diff {
                path,
                start_line,
                old_text,
                new_text,
                ..
            } = block
            else {
                continue;
            };
            let Some(new_text) = new_text else {
                continue;
            };
            let Some(raw_path) = path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .or(fallback_path)
            else {
                continue;
            };
            let resolved = resolve_location_path(raw_path, workdir);
            diff_blocks.push(json!({
                "type": "diff",
                "path": resolved,
                "oldText": old_text,
                "newText": new_text,
            }));
            let line = start_line
                .and_then(|n| u64::try_from(n).ok())
                .filter(|&n| n >= 1);
            merge_location(&mut locations, resolved, line);
        }
    }

    let rendered_content = if !diff_blocks.is_empty() {
        diff_blocks
    } else if !content.is_empty() {
        vec![json!({
            "type": "content",
            "content": { "type": "text", "text": content },
        })]
    } else {
        Vec::new()
    };

    let rendered_locations = locations
        .into_iter()
        .map(|(path, line)| build_location_value(&path, line))
        .collect();

    ToolResultUpdate {
        content: rendered_content,
        locations: rendered_locations,
    }
}

/// Builds an ACP `usage_update` notification payload from context token usage and accumulated
/// session cost in micro-dollars.
#[expect(
    clippy::cast_precision_loss,
    reason = "display-only USD conversion from accumulated micro-dollars"
)]
#[must_use]
pub(crate) fn build_usage_update(
    used_tokens: u64,
    context_window: Option<u64>,
    cumulative_cost_micros: Option<i64>,
) -> Value {
    let mut update = json!({
        "sessionUpdate": "usage_update",
        "used": used_tokens,
        "size": context_window.unwrap_or(0),
    });
    if let Some(micros) = cumulative_cost_micros {
        update["cost"] = json!({
            "amount": (micros as f64) / 1_000_000.0,
            "currency": "USD",
        });
    }
    update
}

/// Builds the ACP `PromptResponse.usage` object for a completed prompt turn.
#[must_use]
pub(crate) fn build_prompt_response_usage(turn_usage: Usage) -> Value {
    let mut usage = json!({
        "inputTokens": turn_usage.input_tokens,
        "outputTokens": turn_usage.output_tokens,
        "totalTokens": turn_usage.context_fill(),
    });
    if turn_usage.reasoning_tokens > 0 {
        usage["thoughtTokens"] = json!(turn_usage.reasoning_tokens);
    }
    if turn_usage.cache_read_tokens > 0 {
        usage["cachedReadTokens"] = json!(turn_usage.cache_read_tokens);
    }
    if turn_usage.cache_write_tokens > 0 {
        usage["cachedWriteTokens"] = json!(turn_usage.cache_write_tokens);
    }
    usage
}

/// Builds an ACP `session/update` payload for a background subagent [`TeamEvent`].
///
/// When `structured` is `true`, emits `"sessionUpdate": "team_update"` for lifecycle transitions
/// and user-visible subagent execution events. When `structured` is `false`, emits concise
/// `agent_thought_chunk` summaries only for lifecycle transitions (`Spawned` and `StateChanged`)
/// and returns `None` for incremental `AgentEvent` updates.
#[must_use]
pub(crate) fn build_team_update(event: &TeamEvent, structured: bool) -> Option<Value> {
    if structured {
        build_structured_team_update(event)
    } else {
        build_fallback_team_update(event)
    }
}

fn build_structured_team_update(event: &TeamEvent) -> Option<Value> {
    match event {
        TeamEvent::Spawned(snapshot) => {
            let (state, error) = encode_teammate_state(&snapshot.state);
            let mut update = json!({
                "sessionUpdate": "team_update",
                "event": "spawned",
                "name": snapshot.name,
                "description": snapshot.description,
                "model": snapshot.model,
                "lifecycle": encode_spawn_lifecycle(snapshot.lifecycle),
                "state": state,
                "turns": snapshot.turns,
            });
            if let Some(profile) = &snapshot.profile {
                update["profile"] = json!(profile);
            }
            if let Some(reasoning_effort) = snapshot.reasoning_effort {
                update["reasoningEffort"] = json!(reasoning_effort);
            }
            if let Some(context_window) = snapshot.context_window {
                update["contextWindow"] = json!(context_window);
            }
            if let Some(session_id) = &snapshot.session_id {
                update["sessionId"] = json!(session_id);
            }
            if let Some(error) = error {
                update["error"] = json!(error);
            }
            Some(update)
        }

        TeamEvent::StateChanged {
            name,
            model,
            state,
            turns,
            session_id,
        } => {
            let (state_str, error) = encode_teammate_state(state);
            let mut update = json!({
                "sessionUpdate": "team_update",
                "event": "state_changed",
                "name": name,
                "model": model,
                "state": state_str,
                "turns": turns,
            });
            if let Some(session_id) = session_id {
                update["sessionId"] = json!(session_id);
            }
            if let Some(error) = error {
                update["error"] = json!(error);
            }
            Some(update)
        }

        TeamEvent::AgentEvent { name, event } => build_structured_team_agent_event(name, event),
        TeamEvent::TurnCost { .. } => None,
    }
}

fn build_structured_team_agent_event(name: &str, event: &AgentEvent) -> Option<Value> {
    match event {
        AgentEvent::TextDelta(text) if !text.is_empty() => Some(json!({
            "sessionUpdate": "team_update",
            "event": "agent_event",
            "name": name,
            "kind": "text_delta",
            "text": text,
        })),

        AgentEvent::ThinkingDelta(text) if !text.is_empty() => Some(json!({
            "sessionUpdate": "team_update",
            "event": "agent_event",
            "name": name,
            "kind": "thinking_delta",
            "text": text,
        })),

        AgentEvent::ToolCallStart {
            id,
            name: tool_name,
            summary,
            ..
        } => {
            let mut update = json!({
                "sessionUpdate": "team_update",
                "event": "agent_event",
                "name": name,
                "kind": "tool_call_start",
                "toolCallId": id,
                "toolName": tool_name,
            });
            if let Some(summary) = summary {
                update["summary"] = json!(summary);
            }
            Some(update)
        }

        AgentEvent::ToolResult {
            call_id,
            name: tool_name,
            is_error,
            ..
        } => Some(json!({
            "sessionUpdate": "team_update",
            "event": "agent_event",
            "name": name,
            "kind": "tool_result",
            "toolCallId": call_id,
            "toolName": tool_name,
            "isError": is_error,
        })),

        AgentEvent::Error(message) => Some(json!({
            "sessionUpdate": "team_update",
            "event": "agent_event",
            "name": name,
            "kind": "error",
            "message": message,
        })),

        AgentEvent::PromptRejected { reason } => Some(json!({
            "sessionUpdate": "team_update",
            "event": "agent_event",
            "name": name,
            "kind": "prompt_rejected",
            "reason": reason,
        })),

        _ => None,
    }
}

fn build_fallback_team_update(event: &TeamEvent) -> Option<Value> {
    let text = match event {
        TeamEvent::Spawned(snapshot) => {
            let name = &snapshot.name;
            let model = &snapshot.model;
            let description = snapshot.description.trim();
            if description.is_empty() {
                format!("[team] Spawned {name} ({model}).")
            } else {
                format!("[team] Spawned {name} ({model}): {description}")
            }
        }

        TeamEvent::StateChanged { name, state, .. } => match state {
            TeammateState::Running => format!("[team] {name} is running."),
            TeammateState::Waiting => format!("[team] {name} is waiting."),
            TeammateState::Completed => format!("[team] {name} completed."),
            TeammateState::Cancelled => format!("[team] {name} was cancelled."),
            TeammateState::Failed(err) => format!("[team] {name} failed: {err}"),
        },

        TeamEvent::AgentEvent { .. } | TeamEvent::TurnCost { .. } => return None,
    };

    Some(json!({
        "sessionUpdate": "agent_thought_chunk",
        "content": { "type": "text", "text": text },
    }))
}

const fn encode_spawn_lifecycle(lifecycle: SpawnLifecycle) -> &'static str {
    match lifecycle {
        SpawnLifecycle::OneShot => "one_shot",
        SpawnLifecycle::Persistent => "persistent",
    }
}

fn encode_teammate_state(state: &TeammateState) -> (&'static str, Option<&str>) {
    match state {
        TeammateState::Running => ("running", None),
        TeammateState::Waiting => ("waiting", None),
        TeammateState::Completed => ("completed", None),
        TeammateState::Cancelled => ("cancelled", None),
        TeammateState::Failed(err) => ("failed", Some(err.as_str())),
    }
}

fn extract_argument_path(arguments: &Value) -> Option<&str> {
    arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
}

fn resolve_location_path(raw: &str, workdir: &Path) -> String {
    let path = Path::new(raw);
    let resolved: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.join(path)
    };
    resolved.display().to_string()
}

fn extract_positive_line(arguments: &Value) -> Option<u64> {
    arguments
        .get("offset")
        .or_else(|| arguments.get("line"))
        .and_then(Value::as_u64)
        .filter(|&n| n >= 1)
}

fn build_location_value(path: &str, line: Option<u64>) -> Value {
    match line {
        Some(line) => json!({ "path": path, "line": line }),
        None => json!({ "path": path }),
    }
}

fn merge_location(locations: &mut Vec<(String, Option<u64>)>, path: String, line: Option<u64>) {
    if let Some((_, existing_line)) = locations.iter_mut().find(|(p, _)| p == &path) {
        if existing_line.is_none() && line.is_some() {
            *existing_line = line;
        }
    } else {
        locations.push((path, line));
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::catalog::ModelPricing;
    use ox_core::client::{StopReason, Usage};
    use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
    use ox_core::test_support::TEST_MODEL;
    use serde_json::json;

    use super::{
        build_prompt_response_usage, build_team_update, build_tool_progress_update,
        build_tool_result_updates, build_usage_update, extract_tool_locations,
    };

    #[test]
    fn extract_tool_locations_resolves_relative_and_absolute_paths() {
        let workdir = Path::new("/workspace/demo");

        assert_eq!(
            extract_tool_locations(&json!({ "path": "src/main.rs", "offset": 42 }), workdir),
            vec![json!({ "path": "/workspace/demo/src/main.rs", "line": 42 })]
        );
        assert_eq!(
            extract_tool_locations(&json!({ "file_path": "/abs/lib.rs", "line": 7 }), workdir),
            vec![json!({ "path": "/abs/lib.rs", "line": 7 })]
        );
        assert_eq!(
            extract_tool_locations(&json!({ "path": "README.md", "offset": 0 }), workdir),
            vec![json!({ "path": "/workspace/demo/README.md" })]
        );
        assert_eq!(
            extract_tool_locations(&json!({ "command": "ls" }), workdir),
            Vec::<serde_json::Value>::new()
        );
    }

    #[test]
    fn build_tool_progress_update_sanitizes_detail_and_drops_blank_input() {
        assert_eq!(
            build_tool_progress_update("call_1", "invoke_subagent: search", "turn 1 · grep"),
            Some(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_1",
                "title": "invoke_subagent: search (turn 1 · grep)",
                "status": "in_progress",
            }))
        );
        assert_eq!(
            build_tool_progress_update("call_2", "invoke_subagent", "  turn 2\n\t·\x07 read  "),
            Some(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_2",
                "title": "invoke_subagent (turn 2 · read)",
                "status": "in_progress",
            }))
        );
        assert_eq!(
            build_tool_progress_update(
                "call_3",
                "invoke_subagent",
                concat!(
                    "\x1b[31m",
                    "turn 3\x1b[0m · \x1b]0;title\x07",
                    "edit\x1b]8;;https://example.com\x1b\\",
                    " file\x1b]8;;\x1b\\"
                ),
            ),
            Some(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_3",
                "title": "invoke_subagent (turn 3 · edit file)",
                "status": "in_progress",
            }))
        );
        assert_eq!(
            build_tool_progress_update("call_4", "invoke_subagent", ""),
            None
        );
        assert_eq!(
            build_tool_progress_update("call_4", "invoke_subagent", "  \t\r\n\x07 "),
            None
        );
        assert_eq!(
            build_tool_progress_update("call_4", "invoke_subagent", "\x1b[31m   \x1b[0m"),
            None
        );
    }

    #[test]
    fn build_tool_result_updates_emits_structured_diffs_for_edit_create_and_delete() {
        let workdir = Path::new("/workspace/demo");

        let edit_display = json!({
            "blocks": [{
                "type": "diff",
                "path": "src/lib.rs",
                "start_line": 12,
                "old_text": "fn alpha() {}\nfn beta() {}\nfn delta() {}\n",
                "new_text": "fn alpha() {}\nfn gamma() {}\nfn delta() {}\n",
                "content": "@@ -11,3 +11,3 @@\n fn alpha() {}\n-fn beta() {}\n+fn gamma() {}\n fn delta() {}"
            }]
        });
        let edit_update = build_tool_result_updates(
            Some(&json!({ "path": "src/lib.rs" })),
            "edited src/lib.rs",
            false,
            Some(edit_display),
            workdir,
        );
        assert_eq!(
            edit_update.content,
            vec![json!({
                "type": "diff",
                "path": "/workspace/demo/src/lib.rs",
                "oldText": "fn alpha() {}\nfn beta() {}\nfn delta() {}\n",
                "newText": "fn alpha() {}\nfn gamma() {}\nfn delta() {}\n",
            })]
        );
        assert_eq!(
            edit_update.locations,
            vec![json!({ "path": "/workspace/demo/src/lib.rs", "line": 12 })]
        );

        let create_display = json!({
            "blocks": [{
                "type": "diff",
                "path": "new.txt",
                "start_line": 1,
                "new_text": "hello\nworld\n",
                "content": "@@ -1,0 +1,2 @@\n+hello\n+world"
            }]
        });
        let create_update = build_tool_result_updates(
            Some(&json!({ "path": "new.txt", "content": "hello\nworld\n" })),
            "wrote new.txt",
            false,
            Some(create_display),
            workdir,
        );
        assert_eq!(
            create_update.content,
            vec![json!({
                "type": "diff",
                "path": "/workspace/demo/new.txt",
                "oldText": null,
                "newText": "hello\nworld\n",
            })]
        );
        assert_eq!(
            create_update.locations,
            vec![json!({ "path": "/workspace/demo/new.txt", "line": 1 })]
        );

        let deletion_display = json!({
            "blocks": [{
                "type": "diff",
                "path": "old.txt",
                "start_line": 1,
                "old_text": "first\nsecond\n",
                "new_text": "",
                "content": "@@ -1,2 +1,0 @@\n-first\n-second"
            }]
        });
        let deleted = build_tool_result_updates(
            Some(&json!({ "path": "old.txt" })),
            "deleted lines",
            false,
            Some(deletion_display),
            workdir,
        );
        assert_eq!(
            deleted.content,
            vec![json!({
                "type": "diff",
                "path": "/workspace/demo/old.txt",
                "oldText": "first\nsecond\n",
                "newText": "",
            })]
        );
        assert_eq!(
            deleted.locations,
            vec![json!({ "path": "/workspace/demo/old.txt", "line": 1 })]
        );
    }

    #[test]
    fn build_tool_result_updates_falls_back_to_text_without_structured_diff_or_on_error() {
        let workdir = Path::new("/workspace/demo");

        let fallback = build_tool_result_updates(
            Some(&json!({ "command": "ls" })),
            "Cargo.toml",
            false,
            None,
            workdir,
        );
        assert_eq!(
            fallback.content,
            vec![json!({
                "type": "content",
                "content": { "type": "text", "text": "Cargo.toml" },
            })]
        );
        assert_eq!(fallback.locations, Vec::<serde_json::Value>::new());

        let diff_without_new_text = json!({
            "blocks": [{
                "type": "diff",
                "path": "huge.rs",
                "start_line": 4,
                "content": "@@ -4,1 +4,1 @@\n-old\n+new"
            }]
        });
        let omitted_text = build_tool_result_updates(
            Some(&json!({ "path": "huge.rs" })),
            "edited huge.rs",
            false,
            Some(diff_without_new_text),
            workdir,
        );
        assert_eq!(
            omitted_text.content,
            vec![json!({
                "type": "content",
                "content": { "type": "text", "text": "edited huge.rs" },
            })]
        );

        let errored_diff = json!({
            "blocks": [{
                "type": "diff",
                "path": "fail.txt",
                "start_line": 1,
                "old_text": "before",
                "new_text": "after",
                "content": "@@ -1,1 +1,1 @@\n-before\n+after"
            }]
        });
        let errored = build_tool_result_updates(
            Some(&json!({ "path": "fail.txt", "content": "ignored" })),
            "permission denied",
            true,
            Some(errored_diff),
            workdir,
        );
        assert_eq!(
            errored.content,
            vec![json!({
                "type": "content",
                "content": { "type": "text", "text": "permission denied" },
            })]
        );
    }

    #[test]
    fn usage_helpers_format_usage_update_and_prompt_response_usage() {
        let turn_usage = Usage {
            input_tokens: 1_000,
            output_tokens: 250,
            reasoning_tokens: 50,
            cache_read_tokens: 400,
            cache_write_tokens: 0,
        };
        let cumulative_usage = Usage {
            input_tokens: 2_000,
            output_tokens: 500,
            reasoning_tokens: 50,
            cache_read_tokens: 400,
            cache_write_tokens: 100,
        };
        let pricing = ModelPricing {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
        };

        let cumulative_cost = pricing.estimate_cost_micros(&cumulative_usage);
        let update = build_usage_update(turn_usage.context_fill(), Some(200_000), cumulative_cost);
        assert_eq!(update["sessionUpdate"], "usage_update");
        assert_eq!(update["used"], 1_650);
        assert_eq!(update["size"], 200_000);
        assert_eq!(update["cost"]["currency"], "USD");
        assert!(update["cost"]["amount"].as_f64().is_some_and(|v| v > 0.0));

        let no_pricing = build_usage_update(turn_usage.context_fill(), None, None);
        assert_eq!(no_pricing["size"], 0);
        assert!(no_pricing.get("cost").is_none());

        let resp_usage = build_prompt_response_usage(turn_usage);
        assert_eq!(
            resp_usage,
            json!({
                "inputTokens": 1_000,
                "outputTokens": 250,
                "totalTokens": 1_650,
                "thoughtTokens": 50,
                "cachedReadTokens": 400,
            })
        );
        assert!(resp_usage.get("cachedWriteTokens").is_none());
    }

    #[test]
    fn build_team_update_emits_structured_lifecycle_updates() {
        let spawned = TeamEvent::Spawned(TeammateSnapshot {
            name: "audit-1".to_owned(),
            description: "audit crate".to_owned(),
            profile: Some("reviewer".to_owned()),
            model: TEST_MODEL.to_owned(),
            reasoning_effort: Some(ox_core::client::ReasoningEffort::High),
            context_window: Some(200_000),
            usage: Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 0,
            session_id: Some("child-session-1".to_owned()),
        });
        assert_eq!(
            build_team_update(&spawned, true),
            Some(json!({
                "sessionUpdate": "team_update",
                "event": "spawned",
                "name": "audit-1",
                "description": "audit crate",
                "profile": "reviewer",
                "model": TEST_MODEL,
                "reasoningEffort": "high",
                "contextWindow": 200_000,
                "lifecycle": "one_shot",
                "state": "running",
                "turns": 0,
                "sessionId": "child-session-1",
            }))
        );

        let failed = TeamEvent::StateChanged {
            name: "audit-1".to_owned(),
            model: TEST_MODEL.to_owned(),
            state: TeammateState::Failed("timeout".to_owned()),
            turns: 2,
            session_id: None,
        };
        assert_eq!(
            build_team_update(&failed, true),
            Some(json!({
                "sessionUpdate": "team_update",
                "event": "state_changed",
                "name": "audit-1",
                "model": TEST_MODEL,
                "state": "failed",
                "turns": 2,
                "error": "timeout",
            }))
        );
    }

    #[test]
    fn build_team_update_emits_structured_agent_events_and_omits_internal_variants() {
        let cases = [
            (
                AgentEvent::TextDelta("hello".to_owned()),
                Some(json!({
                    "sessionUpdate": "team_update",
                    "event": "agent_event",
                    "name": "audit-1",
                    "kind": "text_delta",
                    "text": "hello",
                })),
            ),
            (
                AgentEvent::ThinkingDelta("plan".to_owned()),
                Some(json!({
                    "sessionUpdate": "team_update",
                    "event": "agent_event",
                    "name": "audit-1",
                    "kind": "thinking_delta",
                    "text": "plan",
                })),
            ),
            (
                AgentEvent::ToolCallStart {
                    id: "call-1".to_owned(),
                    name: "read".to_owned(),
                    arguments: json!({ "path": "Cargo.toml" }),
                    summary: Some("Cargo.toml".to_owned()),
                },
                Some(json!({
                    "sessionUpdate": "team_update",
                    "event": "agent_event",
                    "name": "audit-1",
                    "kind": "tool_call_start",
                    "toolCallId": "call-1",
                    "toolName": "read",
                    "summary": "Cargo.toml",
                })),
            ),
            (
                AgentEvent::ToolResult {
                    call_id: "call-1".to_owned(),
                    name: "read".to_owned(),
                    content: "ok".to_owned(),
                    is_error: false,
                    display: None,
                },
                Some(json!({
                    "sessionUpdate": "team_update",
                    "event": "agent_event",
                    "name": "audit-1",
                    "kind": "tool_result",
                    "toolCallId": "call-1",
                    "toolName": "read",
                    "isError": false,
                })),
            ),
            (
                AgentEvent::Error("boom".to_owned()),
                Some(json!({
                    "sessionUpdate": "team_update",
                    "event": "agent_event",
                    "name": "audit-1",
                    "kind": "error",
                    "message": "boom",
                })),
            ),
            (
                AgentEvent::PromptRejected {
                    reason: "policy".to_owned(),
                },
                Some(json!({
                    "sessionUpdate": "team_update",
                    "event": "agent_event",
                    "name": "audit-1",
                    "kind": "prompt_rejected",
                    "reason": "policy",
                })),
            ),
        ];

        for (event, expected) in cases {
            assert_eq!(
                build_team_update(
                    &TeamEvent::AgentEvent {
                        name: "audit-1".to_owned(),
                        event,
                    },
                    true,
                ),
                expected
            );
        }
    }

    #[test]
    fn build_team_update_omits_empty_deltas_and_internal_agent_events() {
        let omitted = [
            AgentEvent::TextDelta(String::new()),
            AgentEvent::ThinkingDelta(String::new()),
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                messages: Vec::new(),
                turns: 1,
            },
        ];

        for event in omitted {
            assert_eq!(
                build_team_update(
                    &TeamEvent::AgentEvent {
                        name: "audit-1".to_owned(),
                        event,
                    },
                    true,
                ),
                None
            );
        }
    }

    #[test]
    fn build_team_update_emits_thought_chunk_only_for_lifecycle_when_unstructured() {
        let spawned = TeamEvent::Spawned(TeammateSnapshot {
            name: "worker-1".to_owned(),
            description: "check tests".to_owned(),
            profile: None,
            model: TEST_MODEL.to_owned(),
            reasoning_effort: None,
            context_window: None,
            usage: Usage::default(),
            lifecycle: SpawnLifecycle::Persistent,
            state: TeammateState::Running,
            turns: 0,
            session_id: None,
        });
        assert_eq!(
            build_team_update(&spawned, false),
            Some(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {
                    "type": "text",
                    "text": format!("[team] Spawned worker-1 ({TEST_MODEL}): check tests"),
                },
            }))
        );

        let completed = TeamEvent::StateChanged {
            name: "worker-1".to_owned(),
            model: TEST_MODEL.to_owned(),
            state: TeammateState::Completed,
            turns: 1,
            session_id: None,
        };
        assert_eq!(
            build_team_update(&completed, false),
            Some(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": {
                    "type": "text",
                    "text": "[team] worker-1 completed.",
                },
            }))
        );

        let delta = TeamEvent::AgentEvent {
            name: "worker-1".to_owned(),
            event: AgentEvent::TextDelta("ignored".to_owned()),
        };
        assert_eq!(build_team_update(&delta, false), None);
    }
}
