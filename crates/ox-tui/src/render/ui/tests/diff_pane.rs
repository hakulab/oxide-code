use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use ox_core::message::Message;
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr as _;

use super::{render_buffer, render_to_string, row_text, test_app};
use crate::app::{App, AppAction, DockSlot, DockState, NormalFocus, PaneKind, SidePane};
use crate::diff::{DiffFile, DiffFileStatus, DiffScope, DiffSnapshot};
use crate::input::overlay::Overlay;
use crate::notices::{Notice, NoticeSeverity};
use crate::render::hit_map::HitTarget;
use crate::render::statusline::{StatusLineConfig, parse_ansi_lines};
use crate::render::ui::compute_dock_layout;
use crate::style::config::{
    LayoutSlot, TuiConfig, TuiLayoutConfig, load_builtin_tui_preset, resolve_tui_config,
};
use crate::test_support::{key, type_text};

#[test]
fn wide_terminal_renders_narrow_diff_sidebar_with_bounded_width_and_diff_styles() {
    let mut app = test_app().with_messages(vec![Message::user("main hello")]);
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::WorkingTree));

    assert_eq!(app.active_side_pane(), Some(SidePane::Diff));

    for (term_w, min_side, max_side) in [(100u16, 35u16, 37u16), (120, 42, 44), (240, 85, 87)] {
        let buf = render_buffer(&app, term_w, 24);
        let split_x = (0..term_w)
            .find(|&x| buf[(x, 0)].symbol() == "╭")
            .expect("diff pane top-left border");
        let side_w = term_w - split_x;
        assert!(
            (min_side..=max_side).contains(&side_w),
            "at width {term_w}, expected diff pane width in {min_side}..={max_side}, got {side_w}"
        );
    }

    let buf = render_buffer(&app, 120, 24);
    let rendered = crate::test_support::buffer_text(&buf);
    assert!(rendered.contains("main hello"));
    assert!(rendered.contains("feat/diff-pane"));
    assert!(rendered.contains("+14"));
    assert!(rendered.contains("-1"));
    assert!(rendered.contains("[Working]"));
    assert!(rendered.contains("ui.rs"));
    assert!(rendered.contains("diff.rs"));
    assert!(rendered.contains("+    new_line();"));
    assert!(rendered.contains("-    old_line();"));

    let split_x = (0..120)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff pane border");
    assert_eq!(
        buf[(split_x, 0)].style().fg,
        app.theme().chrome.border_focused.fg
    );

    let added_cell = (0..24)
        .find_map(|y| {
            (split_x..120)
                .find(|&x| buf[(x, y)].symbol() == "+" && row_text(&buf, y).contains("new_line"))
                .map(|x| &buf[(x, y)])
        })
        .expect("added diff line cell");
    assert_eq!(added_cell.style().fg, app.theme().diff.added.fg);
    assert_eq!(added_cell.style().bg, app.theme().diff.added.bg);

    let removed_cell = (0..24)
        .find_map(|y| {
            (split_x..120)
                .find(|&x| buf[(x, y)].symbol() == "-" && row_text(&buf, y).contains("old_line"))
                .map(|x| &buf[(x, y)])
        })
        .expect("removed diff line cell");
    assert_eq!(removed_cell.style().fg, app.theme().diff.removed.fg);
    assert_eq!(removed_cell.style().bg, app.theme().diff.removed.bg);
}

#[test]
fn diff_pane_supports_clickable_files_scope_toggle_keyboard_nav_and_scroll() {
    let mut app = test_app().with_messages(vec![Message::user("main hello")]);
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::WorkingTree));

    _ = render_buffer(&app, 120, 14);
    assert_eq!(app.diff_pane().expect("diff").selected_file, 0);

    let (file_col, file_row) = find_hit(&app, 120, 14, &HitTarget::DiffFileRow(1));
    assert_eq!(
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            file_col,
            file_row,
        )),
        None
    );
    assert_eq!(
        app.handle_mouse(mouse_event(
            MouseEventKind::Up(MouseButton::Left),
            file_col,
            file_row,
        )),
        None
    );
    assert_eq!(app.diff_pane().expect("diff").selected_file, 1);

    _ = render_buffer(&app, 120, 14);
    app.handle_mouse(mouse_event(MouseEventKind::ScrollDown, file_col, 10));
    assert!(
        app.diff_pane().expect("diff").scroll.offset() > 0,
        "mouse wheel down over DiffPane must scroll diff body"
    );
    assert_eq!(app.scroll(), 0, "main transcript scroll must not change");

    assert_eq!(app.handle_key(key(KeyCode::Char('['))), None);
    assert_eq!(app.diff_pane().expect("diff").selected_file, 0);
    assert_eq!(app.diff_pane().expect("diff").scroll.offset(), 0);

    let (scope_col, scope_row) = find_hit(&app, 120, 14, &HitTarget::DiffScopeToggle);
    assert_eq!(
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            scope_col,
            scope_row,
        )),
        None
    );
    let action = app.handle_mouse(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        scope_col,
        scope_row,
    ));
    assert!(matches!(
        action,
        Some(AppAction::RefreshDiff {
            scope: DiffScope::BranchVsMain,
            manual: true,
            ..
        })
    ));
}

#[test]
fn narrow_terminal_renders_diff_pane_fullscreen_and_hides_to_header_badge_on_esc() {
    let mut cfg = TuiConfig::default();
    cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = test_app()
        .with_tui_config(cfg)
        .with_messages(vec![Message::user("main msg")]);
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::BranchVsMain));

    let demoted = render_to_string(&app, 80, 24);
    assert!(demoted.contains("feat/diff-pane"));
    assert!(demoted.contains("main msg"));

    let fullscreen = render_to_string(&app, 80, 14);
    assert!(fullscreen.contains("feat/diff-pane"));
    assert!(fullscreen.contains("[vs main]"));
    assert!(
        !fullscreen.contains("main msg"),
        "short narrow terminal must render diff pane fullscreen when focused"
    );

    app.open_overlay(Overlay::confirm("Confirm", "Proceed?"));
    let with_overlay = render_to_string(&app, 80, 14);
    assert!(with_overlay.contains("Confirm"));

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(!app.is_diff_pane_focused());
    let unfocused = render_buffer(&app, 80, 14);
    let header = row_text(&unfocused, 0);
    assert!(
        header.contains("• Diff"),
        "unfocused narrow header must show Diff badge, got: {header:?}"
    );

    let reopened = app.toggle_diff_pane();
    assert!(matches!(reopened, Some(AppAction::RefreshDiff { .. })));
    assert!(app.is_diff_pane_open());
    assert!(app.is_diff_pane_focused());
}

#[test]
fn narrow_diff_pane_renders_notice_bar_and_handles_tiny_height() {
    let mut app = test_app()
        .with_statusline(StatusLineConfig::default())
        .with_messages(vec![Message::user("main msg")]);
    app.set_statusline_lines(parse_ansi_lines(["status-row"]));
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::WorkingTree));
    app.upsert_notice(
        Notice::new(
            "tui.mouse_capture",
            NoticeSeverity::Info,
            "Mouse capture: off, native text selection enabled (session only)",
        )
        .queued(),
    );

    let rendered = render_to_string(&app, 80, 20);
    assert!(
        rendered.contains("feat/diff-pane"),
        "narrow diff pane should render diff header:\n{rendered}"
    );
    assert!(
        rendered.contains("Mouse capture: off, native text selection enabled (session only)"),
        "narrow focused diff pane must render primary notice in NoticeBar:\n{rendered}"
    );
    assert!(
        rendered.contains("status-row"),
        "narrow focused diff pane should keep statusline below NoticeBar:\n{rendered}"
    );

    let tiny = render_to_string(&app, 80, 2);
    assert!(
        tiny.contains('╭'),
        "tiny narrow diff pane should still render the diff pane frame:\n{tiny}"
    );
    assert!(
        tiny.contains("status-row"),
        "tiny narrow diff pane should keep the statusline row at height 2:\n{tiny}"
    );
    assert!(
        !tiny.contains("Mouse capture: off"),
        "tiny narrow diff pane must omit notice bar when height 2 leaves no room:\n{tiny}"
    );
}

#[test]
fn shrinking_from_wide_to_narrow_while_diff_unfocused_refocuses_on_toggle() {
    let mut app = test_app().with_messages(vec![Message::user("main msg")]);
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::WorkingTree));

    _ = render_buffer(&app, 120, 20);
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert!(!app.is_diff_pane_focused());

    _ = render_buffer(&app, 80, 20);
    let action = app.toggle_diff_pane();
    assert!(matches!(action, Some(AppAction::RefreshDiff { .. })));
    assert!(app.is_diff_pane_open());
    assert!(app.is_diff_pane_focused());
}

#[test]
fn diff_pane_styles_triple_plus_minus_hunk_lines_and_omits_clean_for_zero_delta_files() {
    let mut app = test_app();
    _ = app.open_diff_pane(true);
    let snap = DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![DiffFile {
            path: "renamed.rs".into(),
            status: DiffFileStatus::Renamed,
            additions: 0,
            deletions: 0,
            patch: String::new(),
        }],
        false,
    );
    app.set_diff_snapshot(snap);

    let rendered = render_to_string(&app, 120, 20);
    assert!(
        !rendered.contains("clean"),
        "non-empty changed file list must not render `clean` header:\n{rendered}"
    );
    assert!(rendered.contains("+0 -0"));

    let hunk_snap = DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![DiffFile {
            path: "notes.md".into(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 1,
            patch: indoc! {"
                @@ -1,2 +1,2 @@
                ----
                +++ added
            "}
            .into(),
        }],
        false,
    );
    app.set_diff_snapshot(hunk_snap);
    let buf = render_buffer(&app, 120, 20);
    let split_x = (0..120)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff border");
    let added_cell = (0..20)
        .find_map(|y| {
            (split_x..120)
                .find(|&x| buf[(x, y)].symbol() == "+" && row_text(&buf, y).contains("+++ added"))
                .map(|x| &buf[(x, y)])
        })
        .expect("triple-plus added line");
    assert_eq!(added_cell.style().fg, app.theme().diff.added.fg);
    let removed_cell = (0..20)
        .find_map(|y| {
            (split_x..120)
                .find(|&x| buf[(x, y)].symbol() == "-" && row_text(&buf, y).contains("----"))
                .map(|x| &buf[(x, y)])
        })
        .expect("quad-minus removed line");
    assert_eq!(removed_cell.style().fg, app.theme().diff.removed.fg);
}

#[test]
fn diff_pane_selected_stats_use_selected_style_and_footer_drops_trailing_hints() {
    let mut app = test_app().with_messages(vec![Message::user("hello")]);
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::WorkingTree));

    let buf = render_buffer(&app, 104, 20);
    let split_x = (0..104)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff border");

    let selected_row_y = (0..20)
        .find(|&y| row_text(&buf, y).contains("ui.rs"))
        .expect("selected file row");
    let plus_x = (split_x..104)
        .find(|&x| buf[(x, selected_row_y)].symbol() == "+")
        .expect("selected +2 stat");
    assert_eq!(
        buf[(plus_x, selected_row_y)].style().fg,
        app.theme().overlay.selected.fg,
        "selected file row stats must use high-contrast overlay.selected foreground"
    );

    let footer_row = (0..20)
        .map(|y| row_text(&buf, y))
        .find(|row| row.contains("[/] file"))
        .expect("diff pane footer row");
    let footer_pane = footer_row
        .split_once('│')
        .map_or(footer_row.as_str(), |(_, right)| right);
    assert!(
        footer_pane.contains("Esc main")
            && footer_pane.contains("q close")
            && !footer_pane.contains("...")
            && !footer_pane.contains("r refresh"),
        "narrow diff footer should prioritize Esc main and q close without mid-word clipping, got: {footer_pane:?}"
    );
}

#[test]
fn diff_pane_sanitizes_escape_and_control_sequences_in_paths_and_patches() {
    let mut app = test_app();
    _ = app.open_diff_pane(true);
    let snap = DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![DiffFile {
            path: "src/\x1b]52;c;ZGF0YQ==\x07evil\x1b[31m.rs".into(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 1,
            patch: indoc! {"
                @@ -1,1 +1,1 @@
                -\x1b[31mold\x1b[0m\x07
                +\x1b]0;title\x07new\r\u{009b}2J
            "}
            .into(),
        }],
        false,
    );
    app.set_diff_snapshot(snap);

    let buf = render_buffer(&app, 120, 20);
    let rendered = render_to_string(&app, 120, 20);
    assert!(
        !rendered.chars().any(|c| c.is_control() && c != '\n'),
        "diff pane must never emit control or escape bytes: {rendered:?}"
    );
    assert!(rendered.contains("src/evil.rs"));
    assert!(rendered.contains("-old"));
    assert!(rendered.contains("+new"));

    let split_x = (0..120)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff border");
    let added_cell = (0..20)
        .find_map(|y| {
            (split_x..120)
                .find(|&x| buf[(x, y)].symbol() == "+" && row_text(&buf, y).contains("+new"))
                .map(|x| &buf[(x, y)])
        })
        .expect("sanitized added line keeps diff style");
    assert_eq!(added_cell.style().fg, app.theme().diff.added.fg);
}

#[test]
fn diff_pane_does_not_wrap_long_lines_shows_overflow_markers_and_fills_row_bg() {
    let mut app = test_app();
    _ = app.open_diff_pane(true);
    let snap = DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![DiffFile {
            path: "src/lib.rs".into(),
            status: DiffFileStatus::Modified,
            additions: 2,
            deletions: 1,
            patch: indoc! {"
                @@ -1,2 +1,3 @@
                -let old_value = compute_something_very_long_for_scrolling();
                +let new_value = compute_something_very_long_for_scrolling();
                +short();
            "}
            .into(),
        }],
        false,
    );
    app.set_diff_snapshot(snap);

    let buf = render_buffer(&app, 104, 20);
    let split_x = (0..104)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff border");
    let inner_x = split_x + 2;
    let right_x = 104 - 3;

    let added_y = (0..20)
        .find(|&y| buf[(inner_x, y)].symbol() == "+" && row_text(&buf, y).contains("let new_value"))
        .expect("added diff row");
    let short_y = added_y + 1;
    assert!(
        row_text(&buf, short_y).contains("+short();"),
        "long diff line must stay on one row without wrapping onto the next line"
    );
    assert_eq!(
        buf[(right_x, added_y)].symbol(),
        "›",
        "clipped right edge must render flush-right overflow marker"
    );
    assert_eq!(
        buf[(right_x, added_y)].style().bg,
        app.theme().diff.added.bg,
        "right overflow marker must inherit added row background"
    );
    for x in inner_x..=right_x {
        assert_eq!(
            buf[(x, short_y)].style().bg,
            app.theme().diff.added.bg,
            "short added line must fill background across full inner width at col {x}"
        );
    }

    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii_cfg =
        resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new()).expect("ascii config");
    let mut ascii_app = test_app().with_tui_config(ascii_cfg);
    _ = ascii_app.open_diff_pane(true);
    ascii_app.set_diff_snapshot(DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![DiffFile {
            path: "src/lib.rs".into(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            patch: "+let new_value = compute_something_very_long_for_scrolling();\n\n".into(),
        }],
        false,
    ));
    let ascii_buf = render_buffer(&ascii_app, 104, 20);
    let ascii_split_x = (0..104)
        .find(|&x| ascii_buf[(x, 0)].symbol() == "+")
        .expect("ascii diff border");
    let ascii_inner_x = ascii_split_x + 2;
    let ascii_added_y = (0..20)
        .find(|&y| {
            ascii_buf[(ascii_inner_x, y)].symbol() == "+"
                && row_text(&ascii_buf, y).contains("let new_value")
        })
        .expect("ascii added row");
    assert_eq!(ascii_buf[(right_x, ascii_added_y)].symbol(), ">");

    assert_eq!(ascii_app.handle_key(key(KeyCode::Right)), None);
    let ascii_panned = render_buffer(&ascii_app, 104, 20);
    assert_eq!(ascii_panned[(ascii_inner_x, ascii_added_y)].symbol(), "<");
    assert_eq!(ascii_panned[(right_x, ascii_added_y)].symbol(), ">");
    assert_eq!(
        ascii_panned[(ascii_inner_x, ascii_added_y + 1)].symbol(),
        " ",
        "empty line must not render a left overflow marker while panned"
    );
}

#[test]
fn diff_pane_horizontal_panning_and_reset_on_file_or_scope_change() {
    let mut app = test_app();
    _ = app.open_diff_pane(true);
    let snap = DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![
            DiffFile {
                path: "src/a.rs".into(),
                status: DiffFileStatus::Modified,
                additions: 1,
                deletions: 0,
                patch: "+0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".into(),
            },
            DiffFile {
                path: "src/b.rs".into(),
                status: DiffFileStatus::Modified,
                additions: 1,
                deletions: 0,
                patch: "+second_file_line".into(),
            },
        ],
        false,
    );
    app.set_diff_snapshot(snap);

    let buf0 = render_buffer(&app, 104, 20);
    let split_x = (0..104)
        .find(|&x| buf0[(x, 0)].symbol() == "╭")
        .expect("diff border");
    let inner_x = split_x + 2;
    let right_x = 104 - 3;
    assert!(app.diff_pane().expect("diff").max_scroll_x() > 0);

    assert_eq!(app.handle_key(key(KeyCode::Right)), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 4);
    let buf1 = render_buffer(&app, 104, 20);
    let line_y = (0..20)
        .find(|&y| buf1[(inner_x, y)].symbol() == "‹")
        .expect("left overflow marker after panning right");
    assert_eq!(
        buf1[(inner_x, line_y)].style().bg,
        app.theme().diff.added.bg,
        "left overflow marker must keep added row background"
    );
    assert_eq!(
        buf1[(inner_x + 1, line_y)].symbol(),
        "4",
        "panning right by 4 with left marker should show source column 5 (`4`) at inner_x + 1"
    );
    assert_eq!(buf1[(right_x, line_y)].symbol(), "›");

    let max_x = app.diff_pane().expect("diff").max_scroll_x();
    app.diff_pane().expect("diff").scroll_x_by(max_x, false);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), max_x);
    let buf_end = render_buffer(&app, 104, 20);
    assert_eq!(buf_end[(inner_x, line_y)].symbol(), "‹");
    assert_eq!(
        buf_end[(right_x, line_y)].symbol(),
        "Z",
        "panning to max_scroll_x must render the final character flush-right with no `›` marker"
    );
    assert_eq!(app.handle_key(key(KeyCode::Char('0'))), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 0);
    _ = render_buffer(&app, 104, 20);

    assert_eq!(app.handle_key(key(KeyCode::Right)), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 4);
    assert_eq!(app.handle_key(key(KeyCode::Char('l'))), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 8);
    assert_eq!(app.handle_key(key(KeyCode::Char('h'))), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 4);
    assert_eq!(app.handle_key(key(KeyCode::Left)), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 0);

    assert_eq!(app.handle_key(key(KeyCode::Right)), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 4);
    assert_eq!(app.handle_key(key(KeyCode::Char(']'))), None);
    assert_eq!(app.diff_pane().expect("diff").selected_file, 1);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 0);

    assert_eq!(app.handle_key(key(KeyCode::Char('['))), None);
    _ = render_buffer(&app, 104, 20);
    assert_eq!(app.handle_key(key(KeyCode::Right)), None);
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 4);
    assert!(matches!(
        app.handle_key(key(KeyCode::Tab)),
        Some(AppAction::RefreshDiff { .. })
    ));
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 0);
}

#[test]
fn diff_pane_horizontal_mouse_wheel_targets_only_diff_pane() {
    let mut app = test_app();
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![DiffFile {
            path: "src/a.rs".into(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            patch: "+0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".into(),
        }],
        false,
    ));

    let buf = render_buffer(&app, 104, 20);
    let split_x = (0..104)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff border");
    let inner_x = split_x + 2;
    let line_y = (0..20)
        .find(|&y| buf[(inner_x, y)].symbol() == "+")
        .expect("diff body line");

    assert_eq!(
        app.handle_mouse(mouse_event(MouseEventKind::ScrollRight, 2, line_y)),
        None
    );
    assert_eq!(
        app.diff_pane().expect("diff").scroll_x(),
        0,
        "horizontal wheel over main transcript must not pan diff pane"
    );

    assert_eq!(
        app.handle_mouse(mouse_event(MouseEventKind::ScrollRight, inner_x, line_y)),
        None
    );
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 4);
    assert_eq!(
        app.handle_mouse(mouse_event(MouseEventKind::ScrollLeft, inner_x, line_y)),
        None
    );
    assert_eq!(app.diff_pane().expect("diff").scroll_x(), 0);

    app.focus_composer();
    type_text(&mut app, "/");
    _ = render_buffer(&app, 104, 20);
    let (popup_col, popup_row) = find_hit(&app, 104, 20, &HitTarget::CompletionRow(0));
    assert_eq!(
        app.handle_mouse(mouse_event(
            MouseEventKind::ScrollRight,
            popup_col,
            popup_row
        )),
        None
    );
    assert_eq!(
        app.diff_pane().expect("diff").scroll_x(),
        0,
        "horizontal wheel inside CompletionPopup must not pan diff pane"
    );
}

#[test]
fn diff_pane_handles_wide_cjk_and_emoji_straddling_horizontal_viewport() {
    let mut app = test_app();
    _ = app.open_diff_pane(true);
    let snap = DiffSnapshot::from_files(
        "main".into(),
        None,
        DiffScope::WorkingTree,
        vec![DiffFile {
            path: "src/i18n.rs".into(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            patch: "+中文测试🚀一二三四五六七八九十甲乙丙丁戊己庚辛壬癸".into(),
        }],
        false,
    );
    app.set_diff_snapshot(snap);

    let buf0 = render_buffer(&app, 104, 20);
    let split_x = (0..104)
        .find(|&x| buf0[(x, 0)].symbol() == "╭")
        .expect("diff border");
    let inner_x = split_x + 2;
    let right_x = 104 - 3;

    // Pan by 1 column directly so `content_start = 2` straddles `中` (columns 1..3).
    app.diff_pane().expect("diff").scroll_x_by(1, false);
    let buf = render_buffer(&app, 104, 20);
    let line_y = (0..20)
        .find(|&y| buf[(inner_x, y)].symbol() == "‹")
        .expect("panned wide-char diff row");
    assert_eq!(buf[(inner_x, line_y)].symbol(), "‹");
    assert_eq!(
        buf[(inner_x + 1, line_y)].symbol(),
        " ",
        "wide grapheme straddling left edge must emit a leading spacer cell"
    );
    assert_eq!(buf[(inner_x + 2, line_y)].symbol(), "文");
    assert_eq!(buf[(right_x, line_y)].symbol(), "›");
    let mut x = inner_x;
    while x <= right_x {
        let cell = &buf[(x, line_y)];
        assert_eq!(
            cell.style().bg,
            app.theme().diff.added.bg,
            "straddled CJK row must keep continuous background fill at col {x}"
        );
        x += u16::try_from(cell.symbol().width().max(1)).expect("cell width fits in u16");
    }
}

#[test]
fn diff_pane_footer_shows_q_close_on_wide_and_narrow_panes() {
    let mut app = test_app().with_messages(vec![Message::user("hello")]);
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::WorkingTree));

    let wide = render_to_string(&app, 104, 20);
    let wide_footer = wide
        .lines()
        .find(|line| line.contains("[/] file"))
        .expect("wide diff footer");
    assert!(
        wide_footer.contains("Esc main") && wide_footer.contains("q close"),
        "wide diff pane footer must show Esc main and q close at 34-col split, got: {wide_footer:?}"
    );

    let extra_wide = render_to_string(&app, 140, 20);
    let extra_wide_footer = extra_wide
        .lines()
        .find(|line| line.contains("[/] file"))
        .expect("extra wide diff footer");
    assert!(
        extra_wide_footer.contains("Tab scope")
            && extra_wide_footer.contains("Esc main")
            && extra_wide_footer.contains("q close"),
        "46-col diff footer must fit Tab scope, Esc main, and q close, got: {extra_wide_footer:?}"
    );

    let narrow = render_to_string(&app, 80, 14);
    let narrow_footer = narrow
        .lines()
        .find(|line| line.contains("[/] file"))
        .expect("narrow diff footer");
    assert!(
        narrow_footer.contains("Tab scope")
            && narrow_footer.contains("←/→ pan")
            && narrow_footer.contains("r refresh")
            && narrow_footer.contains("Esc hide")
            && narrow_footer.contains("q close"),
        "narrow fullscreen diff footer must show all hints, got: {narrow_footer:?}"
    );
}

#[test]
fn wide_side_pane_split_leaves_one_column_divider_for_diff_and_chat() {
    let cfg = TuiLayoutConfig::default();
    for pane in [PaneKind::Diff, PaneKind::SideChat] {
        let mut state = DockState::default();
        state.open_pane(pane, DockSlot::Right);
        let layout =
            compute_dock_layout(Rect::new(0, 0, 120, 24), &state, NormalFocus::Primary, &cfg);
        let side_area = layout.right.expect("right dock");
        let div_area = layout.right_divider.expect("right divider");
        assert_eq!(div_area.x, layout.primary.right());
        assert_eq!(
            side_area.x,
            layout.primary.right() + 1,
            "{pane:?}: expected 1-column divider between primary ({:?}) and right ({side_area:?})",
            layout.primary
        );
    }

    let mut app = test_app().with_messages(vec![Message::user("hello")]);
    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(sample_snapshot(DiffScope::WorkingTree));
    let buf = render_buffer(&app, 120, 20);
    let split_x = (0..120)
        .find(|&x| buf[(x, 0)].symbol() == "╭")
        .expect("diff border");
    let gap_x = split_x - 1;
    for y in 0..20 {
        assert_eq!(
            buf[(gap_x, y)].symbol(),
            "│",
            "column {gap_x} row {y} should remain a clean 1-col gap beside the side pane border"
        );
    }
}

#[test]
fn diff_pane_sanitizes_ansi_and_control_sequences_in_error_messages() {
    let mut app = test_app().with_messages(vec![Message::user("hello")]);
    let AppAction::RefreshDiff { generation, .. } = app.open_diff_pane(true) else {
        panic!("expected RefreshDiff action");
    };
    app.apply_diff_refresh_result(
        generation,
        false,
        Err(concat!(
            "\x1b[31m",
            "fatal:\x1b[0m \x1b]52;c;ZGF0YQ==\x07bad\tref\x07"
        )
        .into()),
    );

    let buf = render_buffer(&app, 120, 16);
    let rendered = crate::test_support::buffer_text(&buf);
    assert!(
        rendered.contains("fatal: bad    ref"),
        "expected sanitized git error text:\n{rendered}"
    );
    assert!(
        !rendered.chars().any(|ch| ch.is_control() && ch != '\n'),
        "diff pane error must not contain raw escape or control characters:\n{rendered:?}"
    );
}

fn sample_snapshot(scope: DiffScope) -> DiffSnapshot {
    let files = vec![
        DiffFile {
            path: "crates/ox-tui/src/render/ui.rs".into(),
            status: DiffFileStatus::Modified,
            additions: 2,
            deletions: 1,
            patch: indoc! {"
                @@ -1,3 +1,4 @@
                 fn render() {
                -    old_line();
                +    new_line();
                +    extra_line();
                 }
            "}
            .into(),
        },
        DiffFile {
            path: "crates/ox-tui/src/diff.rs".into(),
            status: DiffFileStatus::Added,
            additions: 12,
            deletions: 0,
            patch: (0..12)
                .map(|i| format!("+pub const LINE_{i}: usize = {i};"))
                .collect::<Vec<_>>()
                .join("\n"),
        },
    ];
    let base = (scope == DiffScope::BranchVsMain).then(|| "main".to_owned());
    DiffSnapshot::from_files("feat/diff-pane".into(), base, scope, files, false)
}

fn find_hit(app: &App, width: u16, height: u16, target: &HitTarget) -> (u16, u16) {
    let hits = app.hit_map().borrow();
    for y in 0..height {
        for x in 0..width {
            if hits.hit_test(x, y).as_ref() == Some(target) {
                return (x, y);
            }
        }
    }
    panic!("hit target {target:?} not found in {width}x{height} hit map");
}

const fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}
