//! Pure helpers for ACP rich `session/update` payloads (`locations`, `diff`, and `usage_update`)
//! and `session/prompt` response `usage`.

use std::path::{Path, PathBuf};

use ox_core::catalog::ModelPricing;
use ox_core::client::Usage;
use ox_protocol::display::{DisplayBlock, ToolDisplay};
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

/// Builds rich `content` (`ToolCallContent::Diff` or text fallback) and `locations` for a
/// completed tool call.
#[must_use]
pub(crate) fn build_tool_result_updates(
    tool_name: &str,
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
                content: diff_body,
                ..
            } = block
            else {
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
            let parsed_diff = parse_unified_diff(&diff_body);
            if parsed_diff.old_lines.is_empty() && parsed_diff.new_lines.is_empty() {
                continue;
            }
            let resolved = resolve_location_path(raw_path, workdir);
            let old_value = if tool_name == "write" && parsed_diff.old_lines.is_empty() {
                Value::Null
            } else {
                Value::String(parsed_diff.old_lines.join("\n"))
            };
            let new_text = parsed_diff.new_lines.join("\n");
            diff_blocks.push(json!({
                "type": "diff",
                "path": resolved,
                "oldText": old_value,
                "newText": new_text,
            }));
            merge_location(&mut locations, resolved, parsed_diff.first_hunk_line);
        }
    }

    if !is_error
        && diff_blocks.is_empty()
        && tool_name == "write"
        && let Some(args) = arguments
        && let Some(raw_path) = extract_argument_path(args)
        && let Some(new_text) = args.get("content").and_then(Value::as_str)
    {
        let resolved = resolve_location_path(raw_path, workdir);
        diff_blocks.push(json!({
            "type": "diff",
            "path": resolved,
            "oldText": Value::Null,
            "newText": new_text,
        }));
        merge_location(&mut locations, resolved, Some(1));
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

/// Builds an ACP `usage_update` notification payload from turn and cumulative session usage.
#[must_use]
pub(crate) fn build_usage_update(
    turn_usage: Usage,
    cumulative_usage: Usage,
    context_window: Option<u64>,
    pricing: Option<ModelPricing>,
) -> Value {
    let mut update = json!({
        "sessionUpdate": "usage_update",
        "used": turn_usage.context_fill(),
        "size": context_window.unwrap_or(0),
    });
    if let Some(amount) = pricing.and_then(|rates| rates.estimate_cost_usd(&cumulative_usage)) {
        update["cost"] = json!({
            "amount": amount,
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

struct ParsedDiff {
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    first_hunk_line: Option<u64>,
}

fn parse_unified_diff(diff: &str) -> ParsedDiff {
    let mut old_lines = Vec::new();
    let mut new_lines = Vec::new();
    let mut first_hunk_line = None;
    let mut in_hunk = false;

    for line in diff.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            if first_hunk_line.is_none() {
                first_hunk_line = parse_hunk_new_start(line);
            }
            continue;
        }
        if !in_hunk && (line.starts_with("--- ") || line.starts_with("+++ ")) {
            continue;
        }
        if line.starts_with('\\') {
            continue;
        }
        if let Some(rest) = line.strip_prefix(' ') {
            old_lines.push(rest.to_owned());
            new_lines.push(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix('-') {
            old_lines.push(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix('+') {
            new_lines.push(rest.to_owned());
        }
    }

    ParsedDiff {
        old_lines,
        new_lines,
        first_hunk_line,
    }
}

fn parse_hunk_new_start(header: &str) -> Option<u64> {
    let plus_part = header.split_whitespace().find(|tok| tok.starts_with('+'))?;
    let digits = plus_part
        .strip_prefix('+')?
        .split(',')
        .next()
        .unwrap_or_default();
    digits.parse::<u64>().ok().filter(|&n| n >= 1)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use indoc::indoc;
    use ox_core::catalog::ModelPricing;
    use ox_core::client::Usage;
    use serde_json::json;

    use super::{
        build_prompt_response_usage, build_tool_result_updates, build_usage_update,
        extract_tool_locations,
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
    fn build_tool_result_updates_reconstructs_edit_and_write_diffs_and_falls_back_to_text() {
        let workdir = Path::new("/workspace/demo");

        let edit_display = json!({
            "blocks": [{
                "type": "diff",
                "path": "src/lib.rs",
                "content": indoc! {"
                    --- a/src/lib.rs
                    +++ b/src/lib.rs
                    @@ -10,3 +12,3 @@
                     fn alpha() {}
                    -fn beta() {}
                    +fn gamma() {}
                     fn delta() {}"
                }
            }]
        });
        let edit_update = build_tool_result_updates(
            "edit",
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
                "oldText": "fn alpha() {}\nfn beta() {}\nfn delta() {}",
                "newText": "fn alpha() {}\nfn gamma() {}\nfn delta() {}",
            })]
        );
        assert_eq!(
            edit_update.locations,
            vec![json!({ "path": "/workspace/demo/src/lib.rs", "line": 12 })]
        );

        let write_code_display = json!({
            "blocks": [{
                "type": "code",
                "lang": "txt",
                "start_line": 1,
                "content": "hello\nworld"
            }]
        });
        let write_update = build_tool_result_updates(
            "write",
            Some(&json!({ "path": "new.txt", "content": "hello\nworld" })),
            "wrote new.txt",
            false,
            Some(write_code_display),
            workdir,
        );
        assert_eq!(
            write_update.content,
            vec![json!({
                "type": "diff",
                "path": "/workspace/demo/new.txt",
                "oldText": null,
                "newText": "hello\nworld",
            })]
        );
        assert_eq!(
            write_update.locations,
            vec![json!({ "path": "/workspace/demo/new.txt", "line": 1 })]
        );

        let fallback = build_tool_result_updates(
            "bash",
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
    }

    #[test]
    fn build_tool_result_updates_handles_dash_plus_hunk_lines_and_multi_hunk() {
        let workdir = Path::new("/workspace/demo");

        let sql_and_markdown_diff = json!({
            "blocks": [{
                "type": "diff",
                "path": "notes.md",
                "content": indoc! {"
                    --- a/notes.md
                    +++ b/notes.md
                    @@ -1,3 +1,3 @@
                    --- old rule
                    --- keep comment
                    +++ new rule
                    +++ added marker
                    @@ -10,2 +10,1 @@
                     tail
                    -removed"
                }
            }]
        });
        let multi = build_tool_result_updates(
            "edit",
            Some(&json!({ "path": "notes.md" })),
            "edited notes.md",
            false,
            Some(sql_and_markdown_diff),
            workdir,
        );
        assert_eq!(
            multi.content,
            vec![json!({
                "type": "diff",
                "path": "/workspace/demo/notes.md",
                "oldText": "-- old rule\n-- keep comment\ntail\nremoved",
                "newText": "++ new rule\n++ added marker\ntail",
            })]
        );
        assert_eq!(
            multi.locations,
            vec![json!({ "path": "/workspace/demo/notes.md", "line": 1 })]
        );
    }

    #[test]
    fn build_tool_result_updates_handles_deletion_only_empty_diff_and_error() {
        let workdir = Path::new("/workspace/demo");

        let deletion_only = json!({
            "blocks": [{
                "type": "diff",
                "path": "old.txt",
                "content": indoc! {"
                    @@ -1,2 +0,0 @@
                    -first
                    -second"
                }
            }]
        });
        let deleted = build_tool_result_updates(
            "edit",
            Some(&json!({ "path": "old.txt" })),
            "deleted lines",
            false,
            Some(deletion_only),
            workdir,
        );
        assert_eq!(
            deleted.content,
            vec![json!({
                "type": "diff",
                "path": "/workspace/demo/old.txt",
                "oldText": "first\nsecond",
                "newText": "",
            })]
        );

        let empty_diff = json!({
            "blocks": [{
                "type": "diff",
                "path": "noop.txt",
                "content": indoc! {"
                    --- a/noop.txt
                    +++ b/noop.txt"
                }
            }]
        });
        let empty_fallback = build_tool_result_updates(
            "edit",
            Some(&json!({ "path": "noop.txt" })),
            "no changes",
            false,
            Some(empty_diff),
            workdir,
        );
        assert_eq!(
            empty_fallback.content,
            vec![json!({
                "type": "content",
                "content": { "type": "text", "text": "no changes" },
            })]
        );

        let errored = build_tool_result_updates(
            "write",
            Some(&json!({ "path": "fail.txt", "content": "ignored" })),
            "permission denied",
            true,
            None,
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

        let update = build_usage_update(turn_usage, cumulative_usage, Some(200_000), Some(pricing));
        assert_eq!(update["sessionUpdate"], "usage_update");
        assert_eq!(update["used"], 1_650);
        assert_eq!(update["size"], 200_000);
        assert_eq!(update["cost"]["currency"], "USD");
        assert!(update["cost"]["amount"].as_f64().is_some_and(|v| v > 0.0));

        let no_pricing = build_usage_update(turn_usage, cumulative_usage, None, None);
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
}
