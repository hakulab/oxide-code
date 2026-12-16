//! Transcript formatting, fair tool-payload budgeting, file tracking, and summary formatting.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;

use indoc::formatdoc;
use serde_json::Value;

use crate::protocol::{WireContentBlock, WireMessage, WireRole};

const SUMMARY_OPEN_TAG: &str = "<compaction-summary>";
const SUMMARY_CLOSE_TAG: &str = "</compaction-summary>";
const MODIFIED_FILES_TAG: &str = "modified-files";
const READ_FILES_TAG: &str = "read-files";
const MAX_COMPACTION_TOOL_PAYLOAD_CHARS: usize = 64_000;
const TRUNCATION_MARKER: &str = "\n[truncated]";

pub(crate) fn format_transcript(
    messages: &[WireMessage],
    previous_summary: Option<&str>,
    focus: Option<&str>,
    hook_guidance: Option<&str>,
) -> String {
    let mut serialized_tool_calls = Vec::new();
    let mut payload_lengths = Vec::new();
    for msg in messages {
        for block in &msg.content {
            match block {
                WireContentBlock::ToolCall { arguments, .. } => {
                    let serialized = arguments.to_string();
                    payload_lengths.push(serialized.chars().count());
                    serialized_tool_calls.push(serialized);
                }

                WireContentBlock::ToolResult { content, .. } => {
                    payload_lengths.push(content.chars().count());
                }

                _ => {}
            }
        }
    }

    let payload_budgets =
        allocate_fair_budgets(&payload_lengths, MAX_COMPACTION_TOOL_PAYLOAD_CHARS);
    let mut payload_idx = 0usize;
    let mut tool_call_idx = 0usize;

    let mut out = String::new();
    if let Some(prior) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        _ = writeln!(out, "[PREVIOUS SUMMARY]\n{prior}\n");
    }

    for msg in messages {
        let role = match msg.role {
            WireRole::User => "USER",
            WireRole::Assistant => "ASSISTANT",
        };
        _ = writeln!(out, "[{role}]");
        for block in &msg.content {
            match block {
                WireContentBlock::Text { text } => {
                    _ = writeln!(out, "{text}");
                }

                WireContentBlock::ToolCall { name, .. } => {
                    let budget = payload_budgets[payload_idx];
                    payload_idx += 1;
                    let serialized = &serialized_tool_calls[tool_call_idx];
                    tool_call_idx += 1;
                    let rendered =
                        truncate_chars_with_marker(serialized, budget, TRUNCATION_MARKER);
                    _ = writeln!(out, "ToolCall({name}): {rendered}");
                }

                WireContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let status = if *is_error { "error" } else { "ok" };
                    let budget = payload_budgets[payload_idx];
                    payload_idx += 1;
                    let rendered = truncate_chars_with_marker(content, budget, TRUNCATION_MARKER);
                    _ = writeln!(out, "ToolResult({call_id}, {status}): {rendered}");
                }

                WireContentBlock::Attachment {
                    media_type,
                    filename,
                } => {
                    let label = filename.as_deref().unwrap_or("unnamed");
                    _ = writeln!(out, "[Attachment: {label} ({media_type})]");
                }

                WireContentBlock::Other => {}
            }
        }
        out.push('\n');
    }

    if let Some(guidance) = hook_guidance.filter(|s| !s.trim().is_empty()) {
        _ = writeln!(out, "Additional compaction guidance:\n{guidance}\n");
    }
    if let Some(focus) = focus.filter(|s| !s.trim().is_empty()) {
        _ = writeln!(out, "User focus instructions:\n{focus}");
    }

    out
}

pub(crate) fn sanitize_model_summary(raw: &str) -> String {
    let mut cleaned = strip_echoed_metadata_blocks(raw);
    while cleaned.contains(SUMMARY_OPEN_TAG) || cleaned.contains(SUMMARY_CLOSE_TAG) {
        let unwrapped = cleaned
            .replace(SUMMARY_OPEN_TAG, "")
            .replace(SUMMARY_CLOSE_TAG, "");
        cleaned = strip_echoed_metadata_blocks(&unwrapped);
    }
    cleaned
}

fn strip_echoed_metadata_blocks(text: &str) -> String {
    let mut cleaned = text.trim().to_owned();
    for tag in [
        MODIFIED_FILES_TAG,
        READ_FILES_TAG,
        "active-skills",
        "subagent-outputs",
    ] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        cleaned = strip_delimited_blocks(&cleaned, &open, &close);
    }
    strip_delimited_blocks(&cleaned, "<archived-transcript", "/>")
}

fn strip_delimited_blocks(text: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(start) = rest.find(open) {
        let after_open = &rest[start + open.len()..];
        let Some(end_offset) = after_open.find(close) else {
            break;
        };
        let before = rest[..start].trim_end();
        let after = after_open[end_offset + close.len()..].trim_start();
        if !before.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(before);
        }
        rest = after;
    }

    let tail = rest.trim();
    if !tail.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(tail);
    }

    out
}

fn allocate_fair_budgets(lengths: &[usize], total_budget: usize) -> Vec<usize> {
    if lengths.is_empty() {
        return Vec::new();
    }

    let mut allocations = vec![0usize; lengths.len()];
    let mut remaining: Vec<usize> = (0..lengths.len()).collect();
    let mut budget = total_budget;

    while !remaining.is_empty() && budget > 0 {
        let fair_share = budget / remaining.len();
        let mut next_remaining = Vec::with_capacity(remaining.len());
        let mut settled_any = false;

        for &idx in &remaining {
            if lengths[idx] <= fair_share {
                allocations[idx] = lengths[idx];
                budget -= lengths[idx];
                settled_any = true;
            } else {
                next_remaining.push(idx);
            }
        }

        if !settled_any {
            let remainder = budget % remaining.len();
            for (pos, &idx) in remaining.iter().enumerate() {
                allocations[idx] = fair_share + usize::from(pos < remainder);
            }
            break;
        }

        remaining = next_remaining;
    }

    allocations
}

fn truncate_chars_with_marker(text: &str, max_chars: usize, marker: &str) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }

    let marker_chars = marker.chars().count();
    if max_chars <= marker_chars {
        return marker.chars().take(max_chars).collect();
    }

    let keep = max_chars - marker_chars;
    let byte_end = text
        .char_indices()
        .nth(keep)
        .map_or(text.len(), |(idx, _)| idx);

    let mut out = String::with_capacity(byte_end + marker.len());
    out.push_str(&text[..byte_end]);
    out.push_str(marker);
    out
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ExtractedFiles {
    modified: BTreeSet<String>,
    read: BTreeSet<String>,
}

pub(crate) fn extract_files(
    messages: &[WireMessage],
    prior_summary: Option<&str>,
) -> ExtractedFiles {
    let mut files = ExtractedFiles::default();

    if let Some(prior) = prior_summary {
        if let Some(section) = extract_xml_block(prior, MODIFIED_FILES_TAG) {
            for line in section.lines().map(str::trim).filter(|l| !l.is_empty()) {
                files.modified.insert(line.to_owned());
            }
        }
        if let Some(section) = extract_xml_block(prior, READ_FILES_TAG) {
            for line in section.lines().map(str::trim).filter(|l| !l.is_empty()) {
                files.read.insert(line.to_owned());
            }
        }
    }

    let failed_call_ids: HashSet<&str> = messages
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            WireContentBlock::ToolResult {
                call_id,
                is_error: true,
                ..
            } if !call_id.is_empty() => Some(call_id.as_str()),
            _ => None,
        })
        .collect();

    for msg in messages {
        for block in &msg.content {
            let WireContentBlock::ToolCall {
                id,
                name,
                arguments,
            } = block
            else {
                continue;
            };
            if !id.is_empty() && failed_call_ids.contains(id.as_str()) {
                continue;
            }
            let Some(path) = extract_path_arg(arguments) else {
                continue;
            };
            match name.as_str() {
                "write" | "edit" | "multi_edit" | "patch" | "apply_patch" => {
                    files.modified.insert(path.to_owned());
                }

                "read" | "view" | "read_file" => {
                    files.read.insert(path.to_owned());
                }

                _ => {}
            }
        }
    }

    for path in &files.modified {
        files.read.remove(path);
    }

    files
}

fn extract_xml_block<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim())
}

fn extract_path_arg(arguments: &Value) -> Option<&str> {
    ["path", "file_path"]
        .into_iter()
        .filter_map(|key| arguments.get(key).and_then(Value::as_str))
        .map(str::trim)
        .find(|path| !path.is_empty())
}

pub(crate) fn format_summary(body: &str, files: &ExtractedFiles) -> String {
    let mut sections = vec![body.to_owned()];

    if let Some(modified) = format_xml_list(MODIFIED_FILES_TAG, &files.modified) {
        sections.push(modified);
    }
    if let Some(read) = format_xml_list(READ_FILES_TAG, &files.read) {
        sections.push(read);
    }

    sections.join("\n\n")
}

fn format_xml_list(tag: &str, items: &BTreeSet<String>) -> Option<String> {
    if items.is_empty() {
        return None;
    }

    let lines = items
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    Some(formatdoc! {"
        <{tag}>
        {lines}
        </{tag}>"
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use indoc::indoc;
    use serde_json::json;

    use super::{
        ExtractedFiles, MAX_COMPACTION_TOOL_PAYLOAD_CHARS, allocate_fair_budgets, extract_files,
        format_summary, format_transcript, sanitize_model_summary, truncate_chars_with_marker,
    };
    use crate::protocol::{WireContentBlock, WireMessage, WireRole};

    #[test]
    fn format_transcript_renders_all_content_block_variants_and_fairly_budgets_tool_payloads() {
        let small_output = "small tool output";
        let oversized = "x".repeat(MAX_COMPACTION_TOOL_PAYLOAD_CHARS + 1_000);
        let oversized_write = "w".repeat(MAX_COMPACTION_TOOL_PAYLOAD_CHARS + 1_000);
        let messages = vec![
            WireMessage {
                role: WireRole::Assistant,
                content: vec![
                    WireContentBlock::Text {
                        text: "Checking file".to_owned(),
                    },
                    WireContentBlock::ToolCall {
                        id: "c1".to_owned(),
                        name: "read".to_owned(),
                        arguments: json!({ "path": "src/lib.rs" }),
                    },
                    WireContentBlock::ToolCall {
                        id: "c3".to_owned(),
                        name: "write".to_owned(),
                        arguments: json!({ "path": "src/big.rs", "content": oversized_write }),
                    },
                    WireContentBlock::Other,
                ],
            },
            WireMessage {
                role: WireRole::User,
                content: vec![
                    WireContentBlock::ToolResult {
                        call_id: "c1".to_owned(),
                        content: small_output.to_owned(),
                        is_error: false,
                    },
                    WireContentBlock::ToolResult {
                        call_id: "c2".to_owned(),
                        content: oversized,
                        is_error: true,
                    },
                    WireContentBlock::Attachment {
                        media_type: "image/png".to_owned(),
                        filename: Some("shot.png".to_owned()),
                    },
                    WireContentBlock::Attachment {
                        media_type: "application/pdf".to_owned(),
                        filename: None,
                    },
                ],
            },
        ];

        let rendered = format_transcript(&messages, None, None, None);

        assert!(rendered.contains("[ASSISTANT]\nChecking file\n"));
        assert!(rendered.contains(r#"ToolCall(read): {"path":"src/lib.rs"}"#));
        assert!(rendered.contains("ToolCall(write): "));
        assert!(rendered.contains(&format!("ToolResult(c1, ok): {small_output}")));
        assert!(rendered.contains("ToolResult(c2, error): "));
        assert_eq!(rendered.matches("\n[truncated]\n").count(), 2);
        assert!(rendered.contains("[Attachment: shot.png (image/png)]"));
        assert!(rendered.contains("[Attachment: unnamed (application/pdf)]"));
        assert!(rendered.chars().count() < MAX_COMPACTION_TOOL_PAYLOAD_CHARS + 512);
    }

    #[test]
    fn format_transcript_prepends_previous_summary() {
        let prior = indoc! {"
            ## Goal
            Ship compaction."
        };
        let plain_messages = vec![WireMessage {
            role: WireRole::User,
            content: vec![WireContentBlock::Text {
                text: "Next turn".to_owned(),
            }],
        }];

        let with_prepended = format_transcript(&plain_messages, Some(prior), None, None);

        assert!(with_prepended.starts_with("[PREVIOUS SUMMARY]\n## Goal\nShip compaction.\n\n"));
        assert!(with_prepended.contains("[USER]\nNext turn\n"));
    }

    #[test]
    fn sanitize_model_summary_strips_outer_wrapper_and_echoed_xml_blocks() {
        let wrapped_echo = indoc! {r#"
            <compaction-summary>
            <compaction-summary>
            ## Goal
            Ship compaction.

            <modified-files>
            src/old.rs
            </modified-files>

            <read-files>
            Cargo.toml
            </read-files>

            <active-skills>
            <skill name="rust">
            Keep it clean.
            </skill>
            </active-skills>

            <subagent-outputs>
            <subagent task="Audit">
            Clean.
            </subagent>
            </subagent-outputs>

            <archived-transcript session="s1" seq="1..=4" command="ox sessions show s1 --full" />
            </compaction-summary>
            </compaction-summary>"#
        };

        let cleaned = sanitize_model_summary(wrapped_echo);

        assert_eq!(cleaned, "## Goal\nShip compaction.");

        let wrapper_only = indoc! {"
            <compaction-summary>
            <modified-files>
            src/old.rs
            </modified-files>
            </compaction-summary>"
        };

        let cleaned_empty = sanitize_model_summary(wrapper_only);

        assert_eq!(cleaned_empty, "");

        let trailing_metadata = indoc! {"
            <compaction-summary>
            ## Goal
            Ship compaction.
            </compaction-summary>

            <modified-files>
            src/echoed.rs
            </modified-files>"
        };

        let cleaned_trailing = sanitize_model_summary(trailing_metadata);

        assert_eq!(cleaned_trailing, "## Goal\nShip compaction.");
    }

    #[test]
    fn allocate_fair_budgets_distributes_surplus_and_remainder() {
        let cases: &[(&str, &[usize], usize, &[usize])] = &[
            ("empty", &[], 10, &[]),
            ("all_fit", &[3, 4], 10, &[3, 4]),
            ("even_remainder", &[10, 10, 10], 10, &[4, 3, 3]),
            ("small_plus_remainder", &[2, 10, 10], 11, &[2, 5, 4]),
            ("zero_budget", &[5, 5], 0, &[0, 0]),
        ];

        for &(name, lengths, total_budget, expected) in cases {
            let actual = allocate_fair_budgets(lengths, total_budget);

            assert_eq!(actual, expected, "case `{name}`");
        }
    }

    #[test]
    fn truncate_chars_with_marker_respects_utf8_boundaries() {
        let cases = [
            ("fits_exact", "é🚀漢", 3, "...", "é🚀漢"),
            ("multibyte_cut", "é🚀漢字ab", 5, "...", "é🚀..."),
            ("tiny_budget", "é🚀漢字", 2, "...", ".."),
            ("zero_budget", "é🚀漢字", 0, "...", ""),
        ];

        for (name, text, max_chars, marker, expected) in cases {
            let actual = truncate_chars_with_marker(text, max_chars, marker);

            assert_eq!(actual, expected, "case `{name}`");
        }
    }

    #[test]
    fn extract_files_tracks_modified_read_prior_summary_and_skips_failed_calls() {
        let prior = indoc! {"
            ## Goal
            Ship compaction.

            <modified-files>
            src/old_mod.rs
            </modified-files>

            <read-files>
            src/old_read.rs
            src/promoted.rs
            </read-files>
        "};
        let messages = vec![
            WireMessage {
                role: WireRole::Assistant,
                content: vec![
                    WireContentBlock::ToolCall {
                        id: "ok_read".to_owned(),
                        name: "read".to_owned(),
                        arguments: json!({ "path": "  src/fresh_read.rs  " }),
                    },
                    WireContentBlock::ToolCall {
                        id: "fallback_edit".to_owned(),
                        name: "edit".to_owned(),
                        arguments: json!({ "path": "   ", "file_path": " src/promoted.rs " }),
                    },
                    WireContentBlock::ToolCall {
                        id: "failed_write".to_owned(),
                        name: "write".to_owned(),
                        arguments: json!({ "path": "src/failed_write.rs" }),
                    },
                    WireContentBlock::ToolCall {
                        id: "failed_read".to_owned(),
                        name: "read".to_owned(),
                        arguments: json!({ "path": "src/missing.rs" }),
                    },
                    WireContentBlock::ToolCall {
                        id: "ignored_tool".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({ "path": "ignored.rs" }),
                    },
                ],
            },
            WireMessage {
                role: WireRole::User,
                content: vec![
                    WireContentBlock::ToolResult {
                        call_id: "failed_write".to_owned(),
                        content: "permission denied".to_owned(),
                        is_error: true,
                    },
                    WireContentBlock::ToolResult {
                        call_id: "failed_read".to_owned(),
                        content: "not found".to_owned(),
                        is_error: true,
                    },
                ],
            },
        ];

        let files = extract_files(&messages, Some(prior));

        assert_eq!(
            files.modified,
            BTreeSet::from(["src/old_mod.rs".into(), "src/promoted.rs".into()])
        );
        assert_eq!(
            files.read,
            BTreeSet::from(["src/fresh_read.rs".into(), "src/old_read.rs".into()])
        );
    }

    #[test]
    fn format_summary_appends_file_blocks_without_envelope() {
        let files = ExtractedFiles {
            modified: BTreeSet::from(["src/lib.rs".into()]),
            read: BTreeSet::from(["Cargo.toml".into()]),
        };
        let body = indoc! {"
            ## Goal
            Ship it."
        };

        let formatted = format_summary(body, &files);

        assert_eq!(
            formatted,
            indoc! {"
                ## Goal
                Ship it.

                <modified-files>
                src/lib.rs
                </modified-files>

                <read-files>
                Cargo.toml
                </read-files>"
            }
        );
    }

    #[test]
    fn sanitize_model_summary_strips_summary_tags_with_surrounding_prose() {
        let raw = indoc! {"
            Here is the updated summary:
            <compaction-summary>
            ## Goal
            Ship it.

            <modified-files>
            src/echoed.rs
            </modified-files>
            </compaction-summary>
            Let me know if you need anything else."
        };

        let sanitized = sanitize_model_summary(raw);
        assert!(!sanitized.contains(super::SUMMARY_OPEN_TAG));
        assert!(!sanitized.contains(super::SUMMARY_CLOSE_TAG));
        assert!(!sanitized.contains("src/echoed.rs"));
        assert!(sanitized.contains("## Goal\nShip it."));
        assert!(sanitized.contains("Here is the updated summary:"));
        assert!(sanitized.contains("Let me know if you need anything else."));
    }
}
