use std::time::{Duration, Instant};

use ox_protocol::display::{DisplayBlock, ToolDisplay};
use unicode_width::UnicodeWidthStr as _;

use super::super::{
    ArgField, ArgFieldValue, ArgsBlock, ToolCallView, render_tool_call_full, summarize_args,
};
use super::{default_call, line_text, render_lines_at};
use crate::app::ToolCallStatus;
use crate::style::theme::Theme;

#[test]
fn summarize_args_handles_single_key_multi_key_and_raw_arguments() {
    assert_eq!(summarize_args("", 80, false), (None, None));
    assert_eq!(summarize_args("   ", 80, false), (None, None));
    assert_eq!(summarize_args("{}", 80, false), (None, None));
    assert_eq!(summarize_args(" { } ", 80, false), (None, None));

    assert_eq!(
        summarize_args(r#"{"path":"src/lib.rs"}"#, 80, false),
        (Some("src/lib.rs".into()), None)
    );
    assert_eq!(
        summarize_args(r#"{"k":""}"#, 80, false),
        (Some(r#"k="""#.into()), None)
    );
    let (target, overflow) = summarize_args(r#"{"script":"echo a\necho b"}"#, 80, false);
    assert_eq!(target.as_deref(), Some("echo a echo b"));
    assert_eq!(
        overflow,
        Some(ArgsBlock::Object(vec![ArgField {
            key: "script".into(),
            value: ArgFieldValue::Multiline {
                content: "echo a\necho b".into(),
                truncated: false,
                omitted_lines: None,
            },
        }]))
    );

    assert_eq!(
        summarize_args(r#"{"k":1}"#, 80, false),
        (Some("k=1".into()), None)
    );
    assert_eq!(
        summarize_args(r#"{"a":true,"b":null,"c":[]}"#, 80, false),
        (Some("a=true b=null c=[]".into()), None)
    );
    assert_eq!(
        summarize_args(r#"{"empty":{}}"#, 80, false),
        (Some("empty={}".into()), None)
    );
    let (target, overflow) = summarize_args(
        r#"{"a":"","b":"hello world","c":[1,2],"d":{"x":1}}"#,
        80,
        false,
    );
    assert_eq!(
        target.as_deref(),
        Some(r#"b="hello world" a="" c=[2] d={1}"#)
    );
    assert!(matches!(overflow, Some(ArgsBlock::Object(_))));

    let (narrow_target, narrow_overflow) = summarize_args(
        r#"{"a":"","b":"hello world","c":[1,2],"d":{"x":1}}"#,
        30,
        false,
    );
    assert_eq!(
        narrow_target.as_deref(),
        Some(r#"b="hello world" a="" c=[2] +1"#)
    );
    assert!(matches!(narrow_overflow, Some(ArgsBlock::Object(_))));

    assert_eq!(
        summarize_args("[1, 2, 3]", 80, false),
        (Some("[1, 2, 3]".into()), None)
    );
    assert_eq!(summarize_args("42", 80, false), (Some("42".into()), None));
    let payload = "a".repeat(140);
    let long_json = format!(r#""{payload}""#);
    let (long_target, long_overflow) = summarize_args(&long_json, 80, false);
    assert!(long_target.is_some());
    assert!(long_target.as_deref().is_some_and(|t| t.width() <= 80));
    assert!(matches!(
        long_overflow,
        Some(ArgsBlock::Display(DisplayBlock::Code {
            lang: Some(ref lang),
            title: None,
            ..
        })) if lang == "json"
    ));

    assert_eq!(
        summarize_args("single line raw", 80, false),
        (Some("single line raw".into()), None)
    );
    let (raw_target, raw_overflow) = summarize_args("raw\n  arg\tvalue", 80, false);
    assert_eq!(raw_target.as_deref(), Some("raw arg value"));
    assert_eq!(
        raw_overflow,
        Some(ArgsBlock::Display(DisplayBlock::Text {
            title: None,
            content: "raw\n  arg\tvalue".into(),
            is_error: false,
            truncated: false,
            omitted_lines: None,
        }))
    );
}

#[test]
fn summarize_args_github_get_file_contents_prioritizes_identifiers_and_expands_overflow() {
    let args =
        r#"{"fields":["a","b"],"owner":"acme","path":".github/ISSUE_TEMPLATE","repo":"demo-repo"}"#;
    let status = ToolCallStatus::Ok(String::new());
    let call = default_call("GitHub__get_file_contents", args, &status);

    let wide_lines = render_lines_at(call, 140, false, false, Instant::now());
    assert_eq!(
        wide_lines,
        vec![
            "▸ ✓ GitHub__get_file_contents owner=acme repo=demo-repo path=.github/ISSUE_TEMPLATE fields=[2]",
        ]
    );

    let narrow_lines = render_lines_at(call, 80, false, false, Instant::now());
    assert_eq!(
        narrow_lines,
        vec!["▸ ✓ GitHub__get_file_contents owner=acme repo=demo-repo path=.github/ISSUE_T… +1"]
    );
    let narrow_w = narrow_lines[0].width();
    assert!(
        narrow_w <= 80,
        "narrow header overflowed 80 cols: {narrow_w}"
    );

    let expanded_lines = render_lines_at(call, 80, true, false, Instant::now());
    assert_eq!(
        expanded_lines,
        vec![
            "▾ ✓ GitHub__get_file_contents owner=acme repo=demo-repo path=.github/ISSUE_T… +1",
            "  │ owner : acme",
            "  │ repo  : demo-repo",
            "  │ path  : .github/ISSUE_TEMPLATE",
            r#"  │ fields: ["a","b"]"#,
        ]
    );
}

#[test]
fn summarize_args_identifier_priority_supports_aliases_and_demotes_empty_or_container_values() {
    let (alias_target, alias_overflow) = summarize_args(
        r#"{"alpha":"first","prNumber":99,"pr_number":7,"pullNumber":42,"issueNumber":1804,"filePath":"src/main.rs"}"#,
        160,
        false,
    );
    assert_eq!(
        alias_target.as_deref(),
        Some(
            "filePath=src/main.rs issueNumber=1804 pullNumber=42 prNumber=99 pr_number=7 alpha=first"
        )
    );
    assert!(alias_overflow.is_none());

    let (demoted_target, demoted_overflow) = summarize_args(
        r#"{"owner":"","repo":"   ","path":["a","b"],"url":{"host":"x"},"alpha":"ok","count":3,"flag":true}"#,
        160,
        false,
    );
    assert_eq!(
        demoted_target.as_deref(),
        Some(r#"alpha=ok count=3 flag=true owner="" repo="" path=[2] url={1}"#)
    );
    assert!(matches!(demoted_overflow, Some(ArgsBlock::Object(_))));
}

#[test]
fn summarize_args_truncates_quoted_values_cleanly_across_widths_and_vs16() {
    let sweep_cases = [
        (
            r#"{"query":"search term with multiple words","limit":10}"#,
            true,
        ),
        (
            r#"{"owner":"acme","title":"long summary text with spaces","extra":1}"#,
            true,
        ),
        (
            r#"{"owner":"acme","title":"日本語 タイトル 🚀 テスト 文字列","extra":1}"#,
            false,
        ),
        (
            r#"{"owner":"acme","title":"⚠️ alert status check","limit":5}"#,
            false,
        ),
        (r#"{"path":"⚠️alert","n":1}"#, false),
        (
            r#"{"query":"🚀 deploy cluster 日本語 確認","limit":5}"#,
            false,
        ),
    ];

    for ascii in [false, true] {
        for &(args, input_is_ascii) in &sweep_cases {
            for width in 0..=160 {
                let (target, _) = summarize_args(args, width, ascii);
                if let Some(text) = target {
                    let text_w = text.width();
                    assert!(
                        text_w <= width,
                        "width overflow for width={width} ascii={ascii}: got {text_w} ({text:?})"
                    );
                    assert_eq!(
                        text.matches('"').count() % 2,
                        0,
                        "unclosed quote for width={width} ascii={ascii}: {text:?}"
                    );
                    if ascii && input_is_ascii {
                        assert!(
                            text.is_ascii(),
                            "non-ASCII output in ASCII mode for width={width}: {text:?}"
                        );
                    }
                }
            }
        }
    }

    let quoted_ascii = r#"{"query":"long text with many words","limit":10}"#;
    let (full_quoted, full_overflow) = summarize_args(quoted_ascii, 60, false);
    assert_eq!(
        full_quoted.as_deref(),
        Some(r#"query="long text with many words" limit=10"#)
    );
    assert!(full_overflow.is_none());

    let (unicode_quoted, _) = summarize_args(quoted_ascii, 24, false);
    assert_eq!(
        unicode_quoted.as_deref(),
        Some(r#"query="long text wi…" +1"#)
    );

    let (ascii_quoted, _) = summarize_args(quoted_ascii, 24, true);
    assert_eq!(ascii_quoted.as_deref(), Some(r#"query="long text ..." +1"#));
}

#[test]
fn summarize_args_truncates_cjk_values_at_odd_and_even_width_boundaries() {
    let cjk_unquoted = r#"{"path":"日本語テスト","n":1}"#;
    let (cjk_unquoted_full, cjk_unquoted_overflow) = summarize_args(cjk_unquoted, 30, false);
    assert_eq!(cjk_unquoted_full.as_deref(), Some("path=日本語テスト n=1"));
    assert!(cjk_unquoted_overflow.is_none());

    for (width, ascii, expected) in [
        (10, false, "path=… +1"),
        (11, false, "path=日… +1"),
        (12, false, "path=日… +1"),
        (13, false, "path=日本… +1"),
        (12, true, "path=... +1"),
        (13, true, "path=日... +1"),
        (14, true, "path=日... +1"),
        (15, true, "path=日本... +1"),
    ] {
        let (actual, overflow) = summarize_args(cjk_unquoted, width, ascii);
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "unquoted CJK boundary width={width} ascii={ascii}"
        );
        assert!(matches!(overflow, Some(ArgsBlock::Object(_))));
    }

    let cjk_quoted = r#"{"query":"日本語 テスト","n":1}"#;
    let (cjk_quoted_full, cjk_quoted_overflow) = summarize_args(cjk_quoted, 30, false);
    assert_eq!(
        cjk_quoted_full.as_deref(),
        Some(r#"query="日本語 テスト" n=1"#)
    );
    assert!(cjk_quoted_overflow.is_none());

    for (width, ascii, expected) in [
        (13, false, r#"query="…" +1"#),
        (14, false, r#"query="日…" +1"#),
        (15, false, r#"query="日…" +1"#),
        (16, false, r#"query="日本…" +1"#),
        (15, true, r#"query="..." +1"#),
        (16, true, r#"query="日..." +1"#),
        (17, true, r#"query="日..." +1"#),
        (18, true, r#"query="日本..." +1"#),
    ] {
        let (actual, overflow) = summarize_args(cjk_quoted, width, ascii);
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "quoted CJK boundary width={width} ascii={ascii}"
        );
        assert!(matches!(overflow, Some(ArgsBlock::Object(_))));
    }
}

#[test]
fn summarize_args_overflow_tiers_zero_width_and_lossy_values_fall_back_cleanly() {
    let scalar_args = r#"{"alpha":"abcdefghij","beta":"1"}"#;
    let (scalar_full, scalar_full_overflow) = summarize_args(scalar_args, 40, false);
    assert_eq!(scalar_full.as_deref(), Some("alpha=abcdefghij beta=1"));
    assert!(scalar_full_overflow.is_none());

    for (width, expected) in [
        (14, "alpha=abcd… +1"),
        (10, "alpha=… +1"),
        (9, "alpha +1"),
        (7, "alp… +1"),
        (3, "+2"),
    ] {
        let (actual, overflow) = summarize_args(scalar_args, width, false);
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "first scalar overflow width={width}"
        );
        assert!(matches!(overflow, Some(ArgsBlock::Object(_))));
    }

    let low_signal_args = r#"{"alpha":"","beta":false}"#;
    let (low_full, low_full_overflow) = summarize_args(low_signal_args, 30, false);
    assert_eq!(low_full.as_deref(), Some(r#"alpha="" beta=false"#));
    assert!(low_full_overflow.is_none());

    for (width, expected) in [(10, "alpha +1"), (7, "alp… +1")] {
        let (actual, overflow) = summarize_args(low_signal_args, width, false);
        assert_eq!(
            actual.as_deref(),
            Some(expected),
            "first low-signal overflow width={width}"
        );
        assert_eq!(
            actual
                .as_deref()
                .map_or(0, |text| text.matches('"').count() % 2),
            0,
            "unclosed quote for width={width}: {actual:?}"
        );
        assert!(matches!(overflow, Some(ArgsBlock::Object(_))));
    }

    let (zero_target, zero_overflow) = summarize_args(r#"{"owner":"acme","n":1}"#, 0, false);
    assert_eq!(zero_target, None);
    assert_eq!(
        zero_overflow,
        Some(ArgsBlock::Object(vec![
            ArgField {
                key: "owner".into(),
                value: ArgFieldValue::SingleLine("acme".into()),
            },
            ArgField {
                key: "n".into(),
                value: ArgFieldValue::SingleLine("1".into()),
            },
        ]))
    );

    for (label, args, expected_target) in [
        (
            "tab in multi-key scalar",
            r#"{"path":"a\tb","n":1}"#,
            r#"path="a b" n=1"#,
        ),
        (
            "newline in multi-key scalar",
            r#"{"path":"a\nb","n":1}"#,
            r#"path="a b" n=1"#,
        ),
        (
            "repeated and leading/trailing spaces in multi-key scalar",
            r#"{"query":"  foo   bar  ","n":1}"#,
            r#"query="foo bar" n=1"#,
        ),
    ] {
        let (target, overflow) = summarize_args(args, 80, false);
        assert_eq!(target.as_deref(), Some(expected_target), "{label}");
        assert!(
            matches!(overflow, Some(ArgsBlock::Object(_))),
            "{label}: expected structured object args overflow block, got {overflow:?}"
        );
    }
}

#[test]
fn summarize_args_secondary_identifiers_respect_ellipsis_and_cjk_boundaries() {
    let secondary_ascii = r#"{"owner":"acme","path":"src/main.rs","z":1}"#;
    let (sec_ascii_full, sec_ascii_overflow) = summarize_args(secondary_ascii, 60, false);
    assert_eq!(
        sec_ascii_full.as_deref(),
        Some("owner=acme path=src/main.rs z=1")
    );
    assert!(sec_ascii_overflow.is_none());

    for (label, width, ascii, expected) in [
        ("unicode drop at val_budget=1", 20, false, "owner=acme +2"),
        (
            "unicode keep at val_budget=2",
            21,
            false,
            "owner=acme path=s… +1",
        ),
        ("ascii drop at val_budget=3", 22, true, "owner=acme +2"),
        (
            "ascii keep at val_budget=4",
            23,
            true,
            "owner=acme path=s... +1",
        ),
    ] {
        let (actual, overflow) = summarize_args(secondary_ascii, width, ascii);
        assert_eq!(actual.as_deref(), Some(expected), "{label}");
        assert!(matches!(overflow, Some(ArgsBlock::Object(_))));
    }

    let secondary_cjk = r#"{"owner":"acme","title":"日本語 テスト","z":1}"#;
    let (sec_cjk_full, sec_cjk_overflow) = summarize_args(secondary_cjk, 60, false);
    assert_eq!(
        sec_cjk_full.as_deref(),
        Some(r#"owner=acme title="日本語 テスト" z=1"#)
    );
    assert!(sec_cjk_overflow.is_none());

    for (label, width, ascii, expected) in [
        (
            "unicode drops zero-content CJK title at val_budget=2",
            24,
            false,
            "owner=acme +2",
        ),
        (
            "unicode keeps CJK title at val_budget=3",
            25,
            false,
            r#"owner=acme title="日…" +1"#,
        ),
        (
            "ascii drops zero-content CJK title at val_budget=4",
            26,
            true,
            "owner=acme +2",
        ),
        (
            "ascii keeps CJK title at val_budget=5",
            27,
            true,
            r#"owner=acme title="日..." +1"#,
        ),
    ] {
        let (actual, overflow) = summarize_args(secondary_cjk, width, ascii);
        assert_eq!(actual.as_deref(), Some(expected), "{label}");
        assert!(matches!(overflow, Some(ArgsBlock::Object(_))));
    }
}

#[test]
fn summarize_args_handles_single_key_long_whitespace_and_empty_strings() {
    let repeat = "a".repeat(130);
    let long_value = format!("src/{repeat}/mod.rs");
    assert!(long_value.len() > 120);
    let long_args = format!(r#"{{"path":"{long_value}"}}"#);

    let (wide_target, wide_overflow) = summarize_args(&long_args, 160, false);
    assert_eq!(wide_target.as_deref(), Some(long_value.as_str()));
    assert!(wide_overflow.is_none());

    let (narrow_target, narrow_overflow) = summarize_args(&long_args, 40, false);
    let expected_prefix = "a".repeat(35);
    assert_eq!(
        narrow_target.as_deref(),
        Some(format!("src/{expected_prefix}…").as_str())
    );
    assert_eq!(
        narrow_overflow,
        Some(ArgsBlock::Object(vec![ArgField {
            key: "path".into(),
            value: ArgFieldValue::SingleLine(long_value.clone()),
        }]))
    );

    let (zero_target, zero_overflow) = summarize_args(&long_args, 0, false);
    assert_eq!(zero_target, None);
    assert_eq!(
        zero_overflow,
        Some(ArgsBlock::Object(vec![ArgField {
            key: "path".into(),
            value: ArgFieldValue::SingleLine(long_value),
        }]))
    );

    let ws_args = r#"{"owner":"   "}"#;
    let (ws_wide_target, ws_wide_overflow) = summarize_args(ws_args, 80, false);
    assert_eq!(ws_wide_target.as_deref(), Some(r#"owner="""#));
    assert_eq!(
        ws_wide_overflow,
        Some(ArgsBlock::Object(vec![ArgField {
            key: "owner".into(),
            value: ArgFieldValue::SingleLine("   ".into()),
        }]))
    );

    let (ws_narrow_target, ws_narrow_overflow) = summarize_args(ws_args, 4, false);
    assert_eq!(ws_narrow_target.as_deref(), Some("own…"));
    assert_eq!(
        ws_narrow_overflow,
        Some(ArgsBlock::Object(vec![ArgField {
            key: "owner".into(),
            value: ArgFieldValue::SingleLine("   ".into()),
        }]))
    );

    let empty_args = r#"{"owner":""}"#;
    let (empty_wide_target, empty_wide_overflow) = summarize_args(empty_args, 80, false);
    assert_eq!(empty_wide_target.as_deref(), Some(r#"owner="""#));
    assert!(empty_wide_overflow.is_none());

    let expected_empty_narrow = [
        (7, Some("owner")),
        (5, Some("owner")),
        (4, Some("own…")),
        (1, Some("…")),
        (0, None),
    ];
    for width in 0..=7 {
        let (target, overflow) = summarize_args(empty_args, width, false);
        assert_eq!(
            overflow,
            Some(ArgsBlock::Object(vec![ArgField {
                key: "owner".into(),
                value: ArgFieldValue::SingleLine(String::new()),
            }])),
            "empty single-key string at width={width} must emit overflow"
        );
        if let Some(ref text) = target {
            let text_w = text.width();
            assert!(
                text_w <= width,
                "width overflow at width={width}: got {text_w} ({text:?})"
            );
            assert_eq!(
                text.matches('"').count() % 2,
                0,
                "unclosed quote at width={width}: {text:?}"
            );
        }
        if let Some(&(_, expected)) = expected_empty_narrow.iter().find(|&&(w, _)| w == width) {
            assert_eq!(target.as_deref(), expected, "width={width}");
        }
    }
}

#[test]
fn summarize_args_sanitizes_ansi_and_control_keys() {
    let ansi_multi = concat!(r#"{"\u001b[31m"#, r#"key\tname\u001b[0m":"val","n":1}"#);
    let (ansi_target, ansi_overflow) = summarize_args(ansi_multi, 80, false);
    assert_eq!(ansi_target.as_deref(), Some("key name=val n=1"));
    assert_eq!(
        ansi_overflow,
        Some(ArgsBlock::Object(vec![
            ArgField {
                key: "key name".into(),
                value: ArgFieldValue::SingleLine("val".into()),
            },
            ArgField {
                key: "n".into(),
                value: ArgFieldValue::SingleLine("1".into()),
            },
        ]))
    );

    let ctrl_multi = r#"{"\u001b[31m\t":"longvalue","z":1}"#;
    let (ctrl_wide_target, ctrl_wide_overflow) = summarize_args(ctrl_multi, 80, false);
    assert_eq!(ctrl_wide_target.as_deref(), Some("=longvalue z=1"));
    assert!(matches!(ctrl_wide_overflow, Some(ArgsBlock::Object(_))));

    let (ctrl_narrow_target, ctrl_narrow_overflow) = summarize_args(ctrl_multi, 4, false);
    assert_eq!(ctrl_narrow_target.as_deref(), Some("+2"));
    assert!(matches!(ctrl_narrow_overflow, Some(ArgsBlock::Object(_))));

    let ctrl_empty_multi = r#"{"\u001b[31m\t":"","z":false}"#;
    let (ctrl_empty_narrow, ctrl_empty_overflow) = summarize_args(ctrl_empty_multi, 5, false);
    assert_eq!(ctrl_empty_narrow.as_deref(), Some("+2"));
    assert!(matches!(ctrl_empty_overflow, Some(ArgsBlock::Object(_))));

    let ansi_single = concat!(r#"{"\u001b[31m"#, r#"key\tname\u001b[0m":"line1\nline2"}"#);
    let (ansi_single_target, ansi_single_overflow) = summarize_args(ansi_single, 80, false);
    assert_eq!(ansi_single_target.as_deref(), Some("line1 line2"));
    assert_eq!(
        ansi_single_overflow,
        Some(ArgsBlock::Object(vec![ArgField {
            key: "key name".into(),
            value: ArgFieldValue::Multiline {
                content: "line1\nline2".into(),
                truncated: false,
                omitted_lines: None,
            },
        }]))
    );

    let ctrl_single = r#"{"\u001b[31m\t":"line1\nline2"}"#;
    let (ctrl_single_target, ctrl_single_overflow) = summarize_args(ctrl_single, 80, false);
    assert_eq!(ctrl_single_target.as_deref(), Some("line1 line2"));
    assert_eq!(
        ctrl_single_overflow,
        Some(ArgsBlock::Object(vec![ArgField {
            key: String::new(),
            value: ArgFieldValue::Multiline {
                content: "line1\nline2".into(),
                truncated: false,
                omitted_lines: None,
            },
        }]))
    );
}

#[test]
fn render_tool_call_summarizes_args_with_text_and_diff_badges_at_constrained_widths() {
    let now = Instant::now();

    let search_args = r#"{"owner":"acme","query":"hello world search","limit":10}"#;
    let ok_status = ToolCallStatus::Ok(String::new());
    let text_badge_display = ToolDisplay::default().with_preview("3 matches");
    let text_badge_call = ToolCallView {
        display: Some(&text_badge_display),
        duration: Some(Duration::from_millis(1400)),
        ..default_call("search", search_args, &ok_status)
    };

    let wide_text_badge = render_lines_at(text_badge_call, 100, false, false, now);
    assert_eq!(
        wide_text_badge,
        vec![r#"  ✓ search owner=acme query="hello world search" limit=10  3 matches  1.4s"#]
    );

    let narrow_text_badge = render_lines_at(text_badge_call, 60, false, false, now);
    assert_eq!(
        narrow_text_badge,
        vec![r#"▸ ✓ search owner=acme query="hello wor…" +1  3 matches  1.4s"#]
    );
    assert_eq!(narrow_text_badge[0].matches('"').count() % 2, 0);

    let expanded_text_badge = render_lines_at(text_badge_call, 60, true, false, now);
    assert_eq!(
        expanded_text_badge,
        vec![
            r#"▾ ✓ search owner=acme query="hello wor…" +1  3 matches  1.4s"#,
            "  │ owner: acme",
            "  │ query: hello world search",
            "  │ limit: 10",
        ]
    );

    let patch_args = r#"{"path":"src/lib.rs","title":"update parser logic","extra":true}"#;
    let diff_display = ToolDisplay::default().with_block(DisplayBlock::Diff {
        path: Some("src/lib.rs".into()),
        lang: None,
        start_line: None,
        additions: Some(4),
        deletions: Some(2),
        old_text: None,
        new_text: None,
        content: "-old\n+new".into(),
        truncated: false,
        omitted_lines: None,
    });
    let diff_call = ToolCallView {
        display: Some(&diff_display),
        duration: Some(Duration::from_millis(2500)),
        ..default_call("patch", patch_args, &ok_status)
    };

    let wide_diff = render_lines_at(diff_call, 100, false, false, now);
    assert_eq!(
        wide_diff,
        vec![r#"▸ ✓ patch path=src/lib.rs title="update parser logic" extra=true  +4 -2  2.5s"#]
    );

    let narrow_diff = render_lines_at(diff_call, 60, false, false, now);
    assert_eq!(
        narrow_diff,
        vec![r#"▸ ✓ patch path=src/lib.rs title="update pa…" +1  +4 -2  2.5s"#]
    );
    assert_eq!(narrow_diff[0].matches('"').count() % 2, 0);

    let expanded_diff = render_lines_at(diff_call, 60, true, false, now);
    assert_eq!(
        expanded_diff[0],
        r#"▾ ✓ patch path=src/lib.rs title="update pa…" +1  +4 -2  2.5s"#
    );
    assert_eq!(expanded_diff[1], "  │ path : src/lib.rs");
    assert_eq!(expanded_diff[2], "  │ title: update parser logic");
    assert_eq!(expanded_diff[3], "  │ extra: true");
    assert!(
        expanded_diff
            .iter()
            .any(|line| line == "  │ src/lib.rs +4 -2"),
        "expected diff block after args block: {expanded_diff:?}"
    );
}

#[test]
fn render_tool_call_summarizes_running_args_with_elapsed_duration_at_constrained_widths() {
    let search_args = r#"{"owner":"acme","query":"hello world search","limit":10}"#;
    let running_status = ToolCallStatus::Running(None);
    let started_at = Instant::now();
    let running_now = started_at + Duration::from_millis(3200);
    let running_call = ToolCallView {
        started_at: Some(started_at),
        ..default_call("search", search_args, &running_status)
    };

    let wide_running = render_lines_at(running_call, 100, false, false, running_now);
    assert_eq!(
        wide_running,
        vec![r#"▸ ⠋ search owner=acme query="hello world search" limit=10  3.2s"#]
    );

    let narrow_running = render_lines_at(running_call, 49, false, false, running_now);
    assert_eq!(
        narrow_running,
        vec![r#"▸ ⠋ search owner=acme query="hello wor…" +1  3.2s"#]
    );
    assert_eq!(narrow_running[0].matches('"').count() % 2, 0);

    let expanded_running = render_lines_at(running_call, 49, true, false, running_now);
    assert_eq!(
        expanded_running,
        vec![
            r#"▾ ⠋ search owner=acme query="hello wor…" +1  3.2s"#,
            "  │ owner: acme",
            "  │ query: hello world search",
            "  │ limit: 10",
        ]
    );
}

#[test]
fn render_expanded_args_formats_multiline_nested_narrow_ansi_and_ascii() {
    let now = Instant::now();
    let status = ToolCallStatus::Ok(String::new());
    let issue_args = serde_json::json!({
        "method": "create",
        "owner": "acme",
        "repo": "demo-repo",
        "issue_number": 42,
        "title": "Fix wheel scroll",
        "labels": ["bug", "tui"],
        "body": "## Summary\nLine with \"quotes\"\n\nSecond paragraph",
        "metadata": {
            "nested": { "priority": "high" }
        }
    })
    .to_string();
    let call = default_call("GitHub__issue_write", &issue_args, &status);

    let expanded = render_lines_at(call, 80, true, false, now);
    assert_eq!(
        &expanded[1..],
        &[
            "  │ owner       : acme",
            "  │ repo        : demo-repo",
            "  │ issue_number: 42",
            "  │ title       : Fix wheel scroll",
            r#"  │ labels      : ["bug","tui"]"#,
            "  │ method      : create",
            "  │ body:",
            "  │   ## Summary",
            r#"  │   Line with "quotes""#,
            "  │ ",
            "  │   Second paragraph",
            "  │ metadata:",
            "  │   {",
            r#"  │     "nested": {"#,
            r#"  │       "priority": "high""#,
            "  │     }",
            "  │   }",
        ]
    );

    // Narrow wrapping preserves 2-space subsequent indent on multiline values.
    let narrow_args =
        r#"{"body":"first line that wraps cleanly across narrow terminal columns\nsecond"}"#;
    let narrow_call = default_call("write_note", narrow_args, &status);
    let narrow = render_lines_at(narrow_call, 30, true, false, now);
    assert_eq!(narrow[1], "  │ body:");
    assert!(
        narrow[2..narrow.len() - 1]
            .iter()
            .all(|line| line.starts_with("  │   ")),
        "wrapped multiline rows must keep 2-space indent: {narrow:?}"
    );
    assert_eq!(narrow.last().map(String::as_str), Some("  │   second"));

    // ANSI sequences in keys and multiline values are stripped.
    let ansi_args = serde_json::json!({
        concat!("\u{1b}[31m", "title\u{1b}[0m"): concat!("\u{1b}[32m", "clean\u{1b}[0m"),
        "body": concat!("\u{1b}[31m", "red line\u{1b}[0m\nplain line")
    })
    .to_string();
    let ansi_call = default_call("ansi_tool", &ansi_args, &status);
    let ansi_lines = render_lines_at(ansi_call, 60, true, false, now);
    assert_eq!(
        &ansi_lines[1..],
        &[
            "  │ title: clean",
            "  │ body:",
            "  │   red line",
            "  │   plain line",
        ]
    );

    // ASCII mode uses `|` gutter rail and keeps body lines purely ASCII.
    let ascii_lines = render_lines_at(call, 40, true, true, now);
    assert!(ascii_lines[1..].iter().all(|l| l.starts_with("  | ")));
    assert!(ascii_lines[1..].iter().all(|l| l.is_ascii()));
}

#[test]
fn render_expanded_args_clamps_huge_multiline_inline_and_shows_full_in_viewer() {
    let now = Instant::now();
    let status = ToolCallStatus::Ok(String::new());
    let huge_body = (1..=450)
        .map(|i| format!("body line {i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    let huge_args = serde_json::json!({
        "owner": "acme",
        "body": huge_body
    })
    .to_string();
    let huge_call = default_call("GitHub__issue_write", &huge_args, &status);

    let inline_lines = render_lines_at(huge_call, 80, true, false, now);
    assert!(
        inline_lines
            .iter()
            .any(|line| line.contains("lines omitted")),
        "inline expanded huge multiline arg must be bounded: {inline_lines:?}"
    );
    assert!(
        inline_lines.len() <= 24,
        "inline expanded huge arg should stay compact, got {} lines",
        inline_lines.len()
    );

    let theme = Theme::default();
    let mut viewer = Vec::new();
    render_tool_call_full(&mut viewer, huge_call, &theme, 80, false, 1000);
    let viewer_lines: Vec<String> = viewer.iter().map(line_text).collect();
    assert!(
        viewer_lines.iter().any(|l| l == "  body line 001"),
        "viewer should contain first line"
    );
    assert!(
        viewer_lines.iter().any(|l| l == "  body line 450"),
        "viewer must not pre-clamp multiline args at MAX_DISPLAY_LINES (400)"
    );
}
