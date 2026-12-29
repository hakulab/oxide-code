use ox_core::message::{
    BackgroundNotification, BackgroundTaskNotification, SubagentNotification,
    SubagentNotificationStatus,
};
use ox_core::plugin::TaskFinalState;
use ratatui::text::Line;

use super::super::tool_call::GutterCtx;
use super::push_background_notification_body;
use crate::style::theme::Theme;
use crate::test_support::line_text;

#[test]
fn push_background_notification_body_handles_empty_placeholders_and_caps() {
    let theme = Theme::default();
    let gutter_ctx = GutterCtx::plain(&theme, 80, true);
    let cases = [
        (
            "completed subagent with blank detail",
            completed_subagent("worker-a", "   \n  "),
            "(no text output)",
        ),
        (
            "failed subagent without detail",
            failed_subagent("worker-b", ""),
            "(no error detail)",
        ),
        (
            "completed task without detail or log path",
            task_notification("build", TaskFinalState::Completed, "", None),
            "(no output)",
        ),
        (
            "failed task without detail or log path",
            task_notification("build", TaskFinalState::Failed, "", None),
            "(no error detail)",
        ),
    ];

    for (label, item, expected_placeholder) in cases {
        let items = [item];

        let mut unlimited = Vec::new();
        let omitted_unlimited =
            push_background_notification_body(&mut unlimited, &items, &gutter_ctx, None, |_, _| 0);
        let texts: Vec<String> = unlimited.iter().map(line_text).collect();
        assert_eq!(texts, vec![expected_placeholder], "{label} (unlimited)");
        assert_eq!(omitted_unlimited, 0, "{label} (unlimited omitted)");

        let mut capped_zero = Vec::new();
        let omitted_zero = push_background_notification_body(
            &mut capped_zero,
            &items,
            &gutter_ctx,
            Some(0),
            |_, _| 0,
        );
        assert!(capped_zero.is_empty(), "{label} (cap 0)");
        assert_eq!(omitted_zero, 1, "{label} (cap 0 omitted)");
    }

    // Subheader fills line 0, so the placeholder itself hits max_lines = Some(1).
    let pair = [
        completed_subagent("worker-a", ""),
        failed_subagent("worker-b", ""),
    ];
    let mut out = Vec::new();
    let omitted =
        push_background_notification_body(&mut out, &pair, &gutter_ctx, Some(1), |_, _| 0);
    let texts: Vec<String> = out.iter().map(line_text).collect();
    assert_eq!(texts, vec!["worker-a (completed)"]);
    assert_eq!(omitted, 2);
}

#[test]
fn push_background_notification_body_truncates_single_failed_subagent_across_caps() {
    let theme = Theme::default();
    let gutter_ctx = GutterCtx::plain(&theme, 80, true);
    let items = [failed_subagent("worker-a", "err-1\nerr-2\nerr-3")];
    let cases: &[(Option<usize>, &[&str], usize)] = &[
        (None, &["err-1", "err-2", "err-3"], 0),
        (Some(0), &[], 3),
        (Some(1), &["err-1"], 2),
        (Some(2), &["err-1", "err-2"], 1),
        (Some(3), &["err-1", "err-2", "err-3"], 0),
    ];

    for &(max_lines, expected_lines, expected_omitted) in cases {
        let mut out = Vec::new();
        let omitted =
            push_background_notification_body(&mut out, &items, &gutter_ctx, max_lines, |_, _| {
                unreachable!("failed subagent does not invoke markdown callback")
            });
        let texts: Vec<String> = out.iter().map(line_text).collect();
        assert_eq!(texts, expected_lines, "max_lines={max_lines:?}");
        assert_eq!(omitted, expected_omitted, "max_lines={max_lines:?}");
    }
}

#[test]
fn push_background_notification_body_truncates_task_detail_and_output_log_footer() {
    let theme = Theme::default();
    let gutter_ctx = GutterCtx::plain(&theme, 80, true);
    let items = [task_notification(
        "cargo-test",
        TaskFinalState::Completed,
        "out-1\nout-2\n",
        Some("/home/u/logs/build.log"),
    )];
    let cases: &[(Option<usize>, &[&str], usize)] = &[
        (
            None,
            &["out-1", "out-2", "Output log: /home/u/logs/build.log"],
            0,
        ),
        (Some(0), &[], 3),
        (Some(1), &["out-1"], 2),
        (Some(2), &["out-1", "out-2"], 1),
        (
            Some(3),
            &["out-1", "out-2", "Output log: /home/u/logs/build.log"],
            0,
        ),
    ];

    for &(max_lines, expected_lines, expected_omitted) in cases {
        let mut out = Vec::new();
        let omitted =
            push_background_notification_body(&mut out, &items, &gutter_ctx, max_lines, |_, _| {
                unreachable!("task notification does not invoke markdown callback")
            });
        let texts: Vec<String> = out.iter().map(line_text).collect();
        assert_eq!(texts, expected_lines, "max_lines={max_lines:?}");
        assert_eq!(omitted, expected_omitted, "max_lines={max_lines:?}");
    }
}

#[test]
fn push_background_notification_body_accumulates_markdown_omissions_and_batch_boundaries() {
    let theme = Theme::default();
    let plain_gutter = GutterCtx::plain(&theme, 80, true);
    let batch = [
        completed_subagent("worker-a", "md-1\nmd-2"),
        failed_subagent("worker-b", "boom-1\nboom-2"),
    ];
    let cases: &[(Option<usize>, &[&str], usize)] = &[
        (
            None,
            &[
                "worker-a (completed)",
                "md-1",
                "md-2",
                "",
                "worker-b (failed)",
                "boom-1",
                "boom-2",
            ],
            0,
        ),
        (Some(0), &[], 4),
        // Subheader fills line 0, so the markdown callback omits both lines and item 1 hits the
        // pre-separator cap.
        (Some(1), &["worker-a (completed)"], 4),
        // Markdown emits 1 line and omits 1, then item 1 hits the cap before the separator.
        (Some(2), &["worker-a (completed)", "md-1"], 3),
        // Item 0 finishes at line 3, so item 1 hits the cap before the separator.
        (Some(3), &["worker-a (completed)", "md-1", "md-2"], 2),
        // Inter-item separator fills line 3, so item 1 hits the cap right after the separator.
        (Some(4), &["worker-a (completed)", "md-1", "md-2", ""], 2),
    ];

    for &(max_lines, expected_lines, expected_omitted) in cases {
        let mut out = Vec::new();
        let omitted = push_background_notification_body(
            &mut out,
            &batch,
            &plain_gutter,
            max_lines,
            |dst, trimmed| push_capped_plain_lines(dst, trimmed, max_lines),
        );
        let texts: Vec<String> = out.iter().map(line_text).collect();
        assert_eq!(texts, expected_lines, "max_lines={max_lines:?}");
        assert_eq!(omitted, expected_omitted, "max_lines={max_lines:?}");
    }

    // Verify a non-empty gutter separator emits the gutter rail between batched items.
    let rail_gutter = GutterCtx::new(&theme, "v", false, 80, true, None);
    let small_batch = [
        completed_subagent("worker-a", "alpha"),
        failed_subagent("worker-b", "boom"),
    ];
    let mut rail_out = Vec::new();
    let rail_omitted = push_background_notification_body(
        &mut rail_out,
        &small_batch,
        &rail_gutter,
        Some(3),
        |dst, trimmed| {
            dst.push(Line::raw(format!("  | {trimmed}")));
            0
        },
    );
    let rail_texts: Vec<String> = rail_out.iter().map(line_text).collect();
    assert_eq!(
        rail_texts,
        vec!["  | worker-a (completed)", "  | alpha", "  | "]
    );
    assert_eq!(rail_omitted, 1);
}

fn push_capped_plain_lines(
    dst: &mut Vec<Line<'static>>,
    trimmed: &str,
    max_lines: Option<usize>,
) -> usize {
    let mut lines = trimmed.lines();
    for line in lines.by_ref() {
        if max_lines.is_some_and(|limit| dst.len() >= limit) {
            return lines.count().saturating_add(1);
        }
        dst.push(Line::raw(line.to_owned()));
    }
    0
}

fn completed_subagent(agent_name: &str, detail: &str) -> BackgroundNotification {
    BackgroundNotification::Subagent(SubagentNotification {
        agent_name: agent_name.to_owned(),
        description: String::new(),
        status: SubagentNotificationStatus::Completed,
        summary: String::new(),
        detail: detail.to_owned(),
    })
}

fn failed_subagent(agent_name: &str, detail: &str) -> BackgroundNotification {
    BackgroundNotification::Subagent(SubagentNotification {
        agent_name: agent_name.to_owned(),
        description: String::new(),
        status: SubagentNotificationStatus::Failed,
        summary: String::new(),
        detail: detail.to_owned(),
    })
}

fn task_notification(
    label: &str,
    status: TaskFinalState,
    detail: &str,
    output_path: Option<&str>,
) -> BackgroundNotification {
    BackgroundNotification::Task(BackgroundTaskNotification {
        task_id: "task-1".to_owned(),
        kind: "shell".to_owned(),
        label: label.to_owned(),
        status,
        exit_code: None,
        duration_ms: None,
        detail: detail.to_owned(),
        output_path: output_path.map(str::to_owned),
    })
}
