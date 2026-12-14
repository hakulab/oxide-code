//! Transcript formatting, fair tool-output budgeting, file tracking, and summary wrapping.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::Value;

use crate::protocol::{WireContentBlock, WireMessage, WireRole};

const SUMMARY_OPEN_TAG: &str = "<compaction-summary>";
const SUMMARY_CLOSE_TAG: &str = "</compaction-summary>";
const MODIFIED_FILES_TAG: &str = "modified-files";
const READ_FILES_TAG: &str = "read-files";
const MAX_COMPACTION_TOOL_OUTPUTS_CHARS: usize = 64_000;
const TRUNCATION_MARKER: &str = "\n[truncated]";

pub(crate) fn format_transcript(
    messages: &[WireMessage],
    focus: Option<&str>,
    hook_guidance: Option<&str>,
) -> String {
    let tool_result_lengths: Vec<usize> = messages
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            WireContentBlock::ToolResult { content, .. } => Some(content.chars().count()),
            _ => None,
        })
        .collect();
    let tool_result_budgets =
        allocate_fair_budgets(&tool_result_lengths, MAX_COMPACTION_TOOL_OUTPUTS_CHARS);
    let mut tool_result_idx = 0usize;

    let mut out = String::new();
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

                WireContentBlock::ToolCall { name, arguments } => {
                    _ = writeln!(out, "ToolCall({name}): {arguments}");
                }

                WireContentBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let status = if *is_error { "error" } else { "ok" };
                    let budget = tool_result_budgets[tool_result_idx];
                    tool_result_idx += 1;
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

    for msg in messages {
        for block in &msg.content {
            let WireContentBlock::ToolCall { name, arguments } = block else {
                continue;
            };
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
    extract_tag_inner(text, &open, &close)
}

fn extract_tag_inner<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)? + start;
    Some(text[start..end].trim())
}

fn extract_path_arg(arguments: &Value) -> Option<&str> {
    arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(crate) fn wrap_summary(
    body: &str,
    files: &ExtractedFiles,
    active_skills: Option<&str>,
    subagent_outputs: Option<&str>,
) -> String {
    let mut out =
        String::with_capacity(SUMMARY_OPEN_TAG.len() + body.len() + SUMMARY_CLOSE_TAG.len() + 64);
    _ = writeln!(out, "{SUMMARY_OPEN_TAG}");
    out.push_str(body);

    push_xml_list(&mut out, MODIFIED_FILES_TAG, &files.modified);
    push_xml_list(&mut out, READ_FILES_TAG, &files.read);

    if let Some(skills) = active_skills
        .map(str::trim)
        .filter(|skills| !skills.is_empty())
    {
        out.push_str("\n\n");
        out.push_str(skills);
    }

    if let Some(outputs) = subagent_outputs
        .map(str::trim)
        .filter(|outputs| !outputs.is_empty())
    {
        out.push_str("\n\n");
        out.push_str(outputs);
    }

    out.push('\n');
    out.push_str(SUMMARY_CLOSE_TAG);
    out
}

fn push_xml_list(out: &mut String, tag: &str, items: &BTreeSet<String>) {
    if items.is_empty() {
        return;
    }
    _ = write!(out, "\n\n<{tag}>");
    for item in items {
        out.push('\n');
        out.push_str(item);
    }
    _ = write!(out, "\n</{tag}>");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use indoc::{formatdoc, indoc};
    use serde_json::json;

    use super::{
        ExtractedFiles, MAX_COMPACTION_TOOL_OUTPUTS_CHARS, SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG,
        allocate_fair_budgets, extract_files, format_transcript, truncate_chars_with_marker,
        wrap_summary,
    };
    use crate::protocol::{WireContentBlock, WireMessage, WireRole};

    #[test]
    fn format_transcript_renders_all_content_block_variants_and_fairly_budgets_tool_outputs() {
        let small_output = "small tool output";
        let oversized = "x".repeat(MAX_COMPACTION_TOOL_OUTPUTS_CHARS + 1_000);
        let messages = vec![
            WireMessage {
                role: WireRole::Assistant,
                content: vec![
                    WireContentBlock::Text {
                        text: "Checking file".to_owned(),
                    },
                    WireContentBlock::ToolCall {
                        name: "read".to_owned(),
                        arguments: json!({ "path": "src/lib.rs" }),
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

        let rendered = format_transcript(&messages, None, None);

        assert!(rendered.contains("[ASSISTANT]\nChecking file\n"));
        assert!(rendered.contains(r#"ToolCall(read): {"path":"src/lib.rs"}"#));
        assert!(rendered.contains(&format!("ToolResult(c1, ok): {small_output}")));
        assert!(rendered.contains("ToolResult(c2, error): "));
        assert!(rendered.contains("\n[truncated]\n"));
        assert!(rendered.contains("[Attachment: shot.png (image/png)]"));
        assert!(rendered.contains("[Attachment: unnamed (application/pdf)]"));
        assert!(rendered.chars().count() < MAX_COMPACTION_TOOL_OUTPUTS_CHARS + 512);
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
            assert_eq!(
                allocate_fair_budgets(lengths, total_budget),
                expected,
                "case `{name}`"
            );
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
            assert_eq!(
                truncate_chars_with_marker(text, max_chars, marker),
                expected,
                "case `{name}`"
            );
        }
    }

    #[test]
    fn extract_files_tracks_modified_read_and_prior_summary() {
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
        let messages = vec![WireMessage {
            role: WireRole::Assistant,
            content: vec![
                WireContentBlock::ToolCall {
                    name: "read".to_owned(),
                    arguments: json!({ "path": "src/fresh_read.rs" }),
                },
                WireContentBlock::ToolCall {
                    name: "edit".to_owned(),
                    arguments: json!({ "file_path": "src/promoted.rs" }),
                },
                WireContentBlock::ToolCall {
                    name: "bash".to_owned(),
                    arguments: json!({ "path": "ignored.rs" }),
                },
            ],
        }];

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
    fn wrap_summary_formats_body_files_and_active_skills() {
        let files = ExtractedFiles {
            modified: BTreeSet::from(["src/lib.rs".into()]),
            read: BTreeSet::from(["Cargo.toml".into()]),
        };
        let skills = indoc! {r#"
            <active-skills>
            <skill name="rust">
            Keep it clean.
            </skill>
            </active-skills>"#
        };

        let subagents = indoc! {r#"
            <subagent-outputs>
            <subagent profile="reviewer" task="Audit parser">
            No issues found.
            </subagent>
            </subagent-outputs>"#
        };

        let body = indoc! {"
            ## Goal
            Ship it."
        };
        let wrapped = wrap_summary(body, &files, Some(skills), Some(subagents));

        assert_eq!(
            wrapped,
            formatdoc! {r#"
                {SUMMARY_OPEN_TAG}
                ## Goal
                Ship it.

                <modified-files>
                src/lib.rs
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
                <subagent profile="reviewer" task="Audit parser">
                No issues found.
                </subagent>
                </subagent-outputs>
                {SUMMARY_CLOSE_TAG}"#
            }
        );
    }
}
