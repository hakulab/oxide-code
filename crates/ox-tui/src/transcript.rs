//! Shared transcript inspection and Markdown export helpers.

use std::fmt::Write as _;

use indoc::{formatdoc, writedoc};
use ox_core::message::{
    BackgroundNotification, BackgroundTaskNotification, SubagentNotification,
    SubagentNotificationStatus,
};

use crate::app::{ToolCallStatus, TranscriptEntry};
use crate::render::markdown::{CodeBlockSnippet, extract_code_blocks};

const SESSION_PREFIX_LEN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExportMetadata<'a> {
    pub(crate) model: &'a str,
    pub(crate) session_id: Option<&'a str>,
}

#[must_use]
pub(crate) fn last_assistant_message(entries: &[TranscriptEntry]) -> Option<&str> {
    entries.iter().rev().find_map(|entry| match entry {
        TranscriptEntry::Assistant(text) => Some(text.as_str()),
        _ => None,
    })
}

/// Skips trailing assistant entries that contain no fenced code blocks.
#[must_use]
pub(crate) fn latest_assistant_code_blocks(
    entries: &[TranscriptEntry],
) -> Option<Vec<CodeBlockSnippet>> {
    entries.iter().rev().find_map(|entry| {
        let TranscriptEntry::Assistant(text) = entry else {
            return None;
        };
        let extracted = extract_code_blocks(text);
        (!extracted.is_empty()).then_some(extracted)
    })
}

#[must_use]
pub(crate) fn text_line_and_byte_counts(text: &str) -> (usize, usize) {
    (text.lines().count(), text.len())
}

#[must_use]
pub(crate) fn default_export_filename(session_id: Option<&str>, now_secs: u64) -> String {
    if let Some(id) = session_id {
        let prefix: String = id
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
            .take(SESSION_PREFIX_LEN)
            .collect();
        if !prefix.is_empty() {
            return format!("ox-export-{prefix}.md");
        }
    }
    format!("ox-export-{now_secs}.md")
}

/// Exports `User`, `Assistant`, `ToolCall`, `Shell`, `CompactionSummary`, and
/// `BackgroundNotification` entries, skipping other variants and returning `None` when empty.
#[must_use]
pub(crate) fn format_transcript_markdown(
    entries: &[TranscriptEntry],
    meta: &ExportMetadata<'_>,
) -> Option<String> {
    let mut sections = Vec::new();
    for entry in entries {
        if let Some(section) = format_entry(entry) {
            sections.push(section);
        }
    }
    if sections.is_empty() {
        return None;
    }

    let mut out = String::from("# Conversation Export\n\n");
    _ = writeln!(out, "- **Model**: `{}`", meta.model);
    if let Some(session_id) = meta.session_id.filter(|id| !id.is_empty()) {
        _ = writeln!(out, "- **Session**: `{session_id}`");
    }

    for section in sections {
        out.push('\n');
        out.push_str(&section);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }

    Some(out)
}

fn format_entry(entry: &TranscriptEntry) -> Option<String> {
    match entry {
        TranscriptEntry::User(message) => {
            let text = message.plain_text();
            Some(formatdoc! {"
                ## User

                {text}
            "})
        }

        TranscriptEntry::Assistant(text) => Some(formatdoc! {"
            ## Assistant

            {text}
        "}),

        TranscriptEntry::ToolCall {
            name,
            arguments,
            status,
            ..
        } => Some(format_tool_call(name, arguments, status)),

        TranscriptEntry::Shell {
            command,
            output,
            exit_code,
            ..
        } => Some(format_shell_entry(command, output, *exit_code)),

        TranscriptEntry::CompactionSummary { summary, .. } => Some(formatdoc! {"
            <details>
            <summary>Compaction Summary</summary>

            {summary}

            </details>
        "}),

        TranscriptEntry::BackgroundNotification { notifications } => {
            format_background_notifications(notifications)
        }

        TranscriptEntry::Thinking(_)
        | TranscriptEntry::System(_)
        | TranscriptEntry::Recap { .. } => None,
    }
}

fn format_tool_call(name: &str, arguments: &str, status: &ToolCallStatus) -> String {
    let status_label = match status {
        ToolCallStatus::Running(_) => "running",
        ToolCallStatus::Ok(_) => "ok",
        ToolCallStatus::Error(_) => "error",
    };

    let name = escape_summary_text(name);
    let mut out = formatdoc! {"
        <details>
        <summary>Tool: <code>{name}</code> ({status_label})</summary>
    "};

    let trimmed_args = arguments.trim();
    if !trimmed_args.is_empty() {
        let fence = safe_fence(trimmed_args);
        _ = writedoc!(
            out,
            "

            ### Arguments

            {fence}json
            {trimmed_args}
            {fence}
            "
        );
    }

    match status {
        ToolCallStatus::Running(_) => {}

        ToolCallStatus::Ok(body) => {
            if !body.is_empty() {
                let fence = safe_fence(body);
                _ = writedoc!(
                    out,
                    "

                    ### Output

                    {fence}
                    {body}
                    {fence}
                    "
                );
            }
        }

        ToolCallStatus::Error(err) => {
            if !err.is_empty() {
                let fence = safe_fence(err);
                _ = writedoc!(
                    out,
                    "

                    ### Error

                    {fence}
                    {err}
                    {fence}
                    "
                );
            }
        }
    }

    out.push_str("\n</details>\n");
    out
}

fn format_shell_entry(command: &str, output: &str, exit_code: Option<i32>) -> String {
    let mut out = String::from("## Shell\n\n");
    let cmd_fence = safe_fence(command);
    _ = writedoc!(
        out,
        "
        {cmd_fence}sh
        {command}
        {cmd_fence}
        "
    );

    if let Some(code) = exit_code {
        _ = writeln!(out, "\nExit code: `{code}`");
    }

    if !output.is_empty() {
        let out_fence = safe_fence(output);
        _ = writedoc!(
            out,
            "

            {out_fence}
            {output}
            {out_fence}
            "
        );
    }

    out
}

fn format_background_notifications(notifications: &[BackgroundNotification]) -> Option<String> {
    if notifications.is_empty() {
        return None;
    }
    let sections: Vec<String> = notifications
        .iter()
        .map(|item| match item {
            BackgroundNotification::Subagent(subagent) => {
                let name = escape_summary_text(&subagent.agent_name);
                let status_label = subagent.status.as_str();
                let mut out = formatdoc! {"
                    <details>
                    <summary>Subagent: <code>{name}</code> ({status_label})</summary>
                "};
                let body = subagent_notification_body(subagent).trim();
                if !body.is_empty() {
                    match subagent.status {
                        SubagentNotificationStatus::Completed => {
                            _ = writedoc!(
                                out,
                                "

                                {body}
                                "
                            );
                        }
                        SubagentNotificationStatus::Failed => {
                            let fence = safe_fence(body);
                            _ = writedoc!(
                                out,
                                "

                                {fence}
                                {body}
                                {fence}
                                "
                            );
                        }
                    }
                }
                out.push_str("\n</details>\n");
                out
            }
            BackgroundNotification::Task(task) => {
                let label = escape_summary_text(task_notification_label(task));
                let status_label = task.status_label();
                let mut out = formatdoc! {"
                    <details>
                    <summary>Background task: <code>{label}</code> ({status_label})</summary>
                "};
                if let Some(body) = task_notification_plain_body(task) {
                    let fence = safe_fence(&body);
                    _ = writedoc!(
                        out,
                        "

                        {fence}
                        {body}
                        {fence}
                        "
                    );
                }
                out.push_str("\n</details>\n");
                out
            }
        })
        .collect();
    Some(sections.join("\n"))
}

#[must_use]
pub(crate) fn subagent_notification_body(subagent: &SubagentNotification) -> &str {
    if subagent.detail.trim().is_empty() {
        subagent.summary.as_str()
    } else {
        subagent.detail.as_str()
    }
}

#[must_use]
pub(crate) fn task_notification_label(task: &BackgroundTaskNotification) -> &str {
    if task.label.trim().is_empty() {
        task.task_id.as_str()
    } else {
        task.label.as_str()
    }
}

#[must_use]
pub(crate) fn task_notification_plain_body(task: &BackgroundTaskNotification) -> Option<String> {
    let mut parts = Vec::new();
    let detail = task.detail.trim();
    if !detail.is_empty() {
        parts.push(detail.to_owned());
    }
    if let Some(path) = task_notification_output_path(task) {
        parts.push(format!("Output log: {path}"));
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[must_use]
pub(crate) fn task_notification_output_path(task: &BackgroundTaskNotification) -> Option<&str> {
    task.output_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
}

fn escape_summary_text(text: &str) -> String {
    let clean = crate::sanitize_single_line_text(text).unwrap_or_default();
    clean
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn safe_fence(content: &str) -> String {
    let mut max_run = 0usize;
    let mut current = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat((max_run + 1).max(3))
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};
    use ox_core::message::{AttachmentSource, BackgroundTaskNotification, ContentBlock};
    use ox_core::plugin::TaskFinalState;
    use ox_core::test_support::TEST_MODEL;

    use super::*;
    use crate::app::UserMessage;

    #[test]
    fn last_assistant_message_returns_latest_assistant_entry() {
        let entries = vec![
            TranscriptEntry::User("hi".into()),
            TranscriptEntry::Assistant("first".into()),
            TranscriptEntry::System("notice".into()),
            TranscriptEntry::Assistant("second".into()),
        ];

        assert_eq!(last_assistant_message(&entries), Some("second"));
        assert_eq!(last_assistant_message(&[]), None);
    }

    #[test]
    fn latest_assistant_code_blocks_skips_assistant_without_code() {
        let with_code = indoc! {"
            Here is code:
            ```rust
            fn main() {}
            ```
        "};
        let entries = vec![
            TranscriptEntry::Assistant(with_code.into()),
            TranscriptEntry::Assistant("no code here".into()),
        ];

        let blocks = latest_assistant_code_blocks(&entries).expect("expected code blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].lang, "rust");
        assert_eq!(blocks[0].code, "fn main() {}\n");
    }

    #[test]
    fn default_export_filename_prefers_sanitized_session_prefix() {
        assert_eq!(
            default_export_filename(Some("session-1234567890"), 1_700_000_000),
            "ox-export-session-.md"
        );
        assert_eq!(
            default_export_filename(None, 1_700_000_000),
            "ox-export-1700000000.md"
        );
        assert_eq!(
            default_export_filename(Some("///"), 1_700_000_000),
            "ox-export-1700000000.md"
        );
    }

    #[test]
    fn format_transcript_markdown_returns_none_for_non_exportable_only() {
        let entries = vec![
            TranscriptEntry::Thinking("hmm".into()),
            TranscriptEntry::System("info".into()),
        ];
        let meta = ExportMetadata {
            model: TEST_MODEL,
            session_id: None,
        };

        assert_eq!(format_transcript_markdown(&entries, &meta), None);
    }

    #[test]
    fn format_transcript_markdown_renders_user_assistant_tool_and_shell() {
        let entries = vec![
            TranscriptEntry::User("list files".into()),
            TranscriptEntry::Thinking("internal thought".into()),
            TranscriptEntry::ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: r#"{"cmd":"ls"}"#.into(),
                summary: None,
                status: ToolCallStatus::Ok("Cargo.toml".into()),
                display: None,
                started_at: None,
                duration: None,
            },
            TranscriptEntry::Assistant("Found `Cargo.toml`.".into()),
            TranscriptEntry::Shell {
                command: "git status -s".into(),
                output: "M src/lib.rs".into(),
                exit_code: Some(0),
                injected: true,
            },
            TranscriptEntry::System("ignored".into()),
        ];
        let meta = ExportMetadata {
            model: TEST_MODEL,
            session_id: Some("session-abc12345"),
        };

        let rendered = format_transcript_markdown(&entries, &meta).expect("expected export");
        let expected = formatdoc! {r#"
            # Conversation Export

            - **Model**: `{TEST_MODEL}`
            - **Session**: `session-abc12345`

            ## User

            list files

            <details>
            <summary>Tool: <code>bash</code> (ok)</summary>

            ### Arguments

            ```json
            {{"cmd":"ls"}}
            ```

            ### Output

            ```
            Cargo.toml
            ```

            </details>

            ## Assistant

            Found `Cargo.toml`.

            ## Shell

            ```sh
            git status -s
            ```

            Exit code: `0`

            ```
            M src/lib.rs
            ```
        "#};

        assert_eq!(rendered, expected);
    }

    #[test]
    fn format_transcript_markdown_renders_compaction_summary() {
        let entries = vec![
            TranscriptEntry::CompactionSummary {
                summary: "Earlier context summarized.".into(),
                archived_session_id: Some("session-abc".into()),
                archived_seq_range: Some((1, 8)),
            },
            TranscriptEntry::User("next step".into()),
        ];
        let meta = ExportMetadata {
            model: TEST_MODEL,
            session_id: None,
        };

        let rendered = format_transcript_markdown(&entries, &meta).expect("expected export");

        let expected = formatdoc! {"
            # Conversation Export

            - **Model**: `{TEST_MODEL}`

            <details>
            <summary>Compaction Summary</summary>

            Earlier context summarized.

            </details>

            ## User

            next step
        "};
        assert_eq!(rendered, expected);
    }

    #[test]
    fn safe_fence_exceeds_longest_backtick_run_and_ignores_tildes() {
        let cases = [
            ("empty", "", "```"),
            ("plain text", "let x = 1;", "```"),
            ("single and double backticks", "a `b` and ``c``", "```"),
            (
                "triple backticks",
                indoc! {"
                    ```rust
                    fn main() {}
                    ```
                "},
                "````",
            ),
            (
                "multiple runs picks longest",
                "`` and ```` and ```",
                "`````",
            ),
            (
                "tildes ignored",
                indoc! {"
                    ~~~
                    tilde fence
                    ~~~
                "},
                "```",
            ),
        ];

        for (name, content, expected) in cases {
            assert_eq!(safe_fence(content), expected, "{name}");
        }
    }

    #[test]
    fn format_transcript_markdown_exports_subagent_notifications_as_details() {
        let meta = ExportMetadata {
            model: TEST_MODEL,
            session_id: None,
        };
        assert_eq!(
            format_transcript_markdown(
                &[TranscriptEntry::BackgroundNotification {
                    notifications: Vec::new(),
                }],
                &meta,
            ),
            None
        );

        let entries = vec![TranscriptEntry::BackgroundNotification {
            notifications: vec![
                BackgroundNotification::Subagent(ox_core::message::SubagentNotification {
                    agent_name: "researcher-1".into(),
                    description: "Audit".into(),
                    status: SubagentNotificationStatus::Completed,
                    summary: "Found 2 items".into(),
                    detail: "Found **2** items.".into(),
                }),
                BackgroundNotification::Subagent(ox_core::message::SubagentNotification {
                    agent_name: "worker-2".into(),
                    description: "Build".into(),
                    status: SubagentNotificationStatus::Failed,
                    summary: "API error 500".into(),
                    detail: r#"{"error":"boom"}"#.into(),
                }),
                BackgroundNotification::Subagent(ox_core::message::SubagentNotification {
                    agent_name: "quiet-3".into(),
                    description: "Ping".into(),
                    status: SubagentNotificationStatus::Completed,
                    summary: "Fallback summary".into(),
                    detail: "   ".into(),
                }),
            ],
        }];
        let rendered = format_transcript_markdown(&entries, &meta).expect("export markdown");
        let expected = formatdoc! {r#"
            # Conversation Export

            - **Model**: `{TEST_MODEL}`

            <details>
            <summary>Subagent: <code>researcher-1</code> (completed)</summary>

            Found **2** items.

            </details>

            <details>
            <summary>Subagent: <code>worker-2</code> (failed)</summary>

            ```
            {{"error":"boom"}}
            ```

            </details>

            <details>
            <summary>Subagent: <code>quiet-3</code> (completed)</summary>

            Fallback summary

            </details>
        "#};
        assert_eq!(rendered, expected);
    }

    #[test]
    fn task_export_escapes_shell_commands_in_html_summaries() {
        let task = BackgroundTaskNotification {
            task_id: "bg-1".into(),
            kind: "bash".into(),
            label: "echo '</summary>' && exit 1".into(),
            status: TaskFinalState::Failed,
            exit_code: Some(1),
            duration_ms: None,
            detail: "failed".into(),
            output_path: None,
        };
        let exported = format_background_notifications(&[BackgroundNotification::Task(task)])
            .expect("task export");
        assert!(
            exported.contains("<code>echo '&lt;/summary&gt;' &amp;&amp; exit 1</code> (exit 1)")
        );
    }

    #[test]
    fn summary_export_collapses_newlines_controls_and_escapes_tool_names() {
        let tool = format_tool_call(
            concat!("\x1b[31m", "read\n</summary>\r\t<img src=x>&", "\x1b[0m"),
            "",
            &ToolCallStatus::Ok("ok".into()),
        );
        assert!(
            tool.contains(
                "<summary>Tool: <code>read &lt;/summary&gt; &lt;img src=x&gt;&amp;</code> (ok)</summary>"
            ),
            "tool summary must sanitize controls/newlines and escape HTML:\n{tool}"
        );

        let task = BackgroundTaskNotification {
            task_id: "bg-2".into(),
            kind: "bash".into(),
            label: "line1\nline2\r\t<script>".into(),
            status: TaskFinalState::Completed,
            exit_code: Some(0),
            duration_ms: None,
            detail: String::new(),
            output_path: None,
        };
        let exported = format_background_notifications(&[BackgroundNotification::Task(task)])
            .expect("task export");
        assert!(
            exported.contains(
                "<summary>Background task: <code>line1 line2 &lt;script&gt;</code> (completed)</summary>"
            ),
            "task summary must stay single-line and escaped:\n{exported}"
        );
    }

    #[test]
    fn format_transcript_markdown_exports_user_attachment_chips_plain() {
        let img = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: Some("shot.png".into()),
            source: AttachmentSource::Base64 {
                data: "AAAA".into(),
            },
        };
        let pdf = ContentBlock::Attachment {
            media_type: "application/pdf".into(),
            filename: Some("spec.pdf".into()),
            source: AttachmentSource::Base64 {
                data: "BBBB".into(),
            },
        };
        let entries = vec![
            TranscriptEntry::User(UserMessage::from_blocks(&[
                ContentBlock::Text {
                    text: "Check ".into(),
                },
                img.clone(),
            ])),
            TranscriptEntry::User(UserMessage::from_blocks(&[img, pdf])),
        ];
        let meta = ExportMetadata {
            model: TEST_MODEL,
            session_id: None,
        };

        let rendered = format_transcript_markdown(&entries, &meta).expect("expected export");
        assert!(rendered.contains("Check [Image #1: shot.png]"));
        assert!(rendered.contains("[Image #1: shot.png] [PDF #2: spec.pdf]"));
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('◫'));
    }
}
