use ox_protocol::tui::TranscriptViewMode;

use super::{ExpandState, ScrollState, TopScrollState};

#[test]
fn scroll_state_unread_tracking_and_clearing() {
    let scroll = ScrollState::new();
    assert!(!scroll.is_scrolled_up());
    assert!(!scroll.has_unread());

    scroll.record_unread_delta(1, 3, 1, 3);
    assert!(!scroll.has_unread());

    scroll.scroll_by(4, true);
    assert!(scroll.is_scrolled_up());

    scroll.record_unread_delta(3, 3, 3, 4);
    assert!(scroll.has_unread_stream());
    assert_eq!(scroll.unread_entries(), 0);
    assert!(scroll.has_unread());

    scroll.record_unread_delta(3, 5, 4, 6);
    assert_eq!(scroll.unread_entries(), 2);

    scroll.scroll_to_bottom();
    assert!(!scroll.is_scrolled_up());
    assert!(!scroll.has_unread());

    scroll.set_offset(3);
    scroll.record_unread_delta(5, 6, 6, 7);
    assert_eq!(scroll.unread_entries(), 1);
    assert_eq!(scroll.clamp(0), 0);
    assert!(!scroll.has_unread());

    scroll.set_offset(2);
    scroll.record_unread_delta(6, 7, 7, 8);
    scroll.scroll_by(2, false);
    assert!(!scroll.has_unread());
}

#[test]
fn top_scroll_reset_clears_stale_viewport_and_max_scroll() {
    let scroll = TopScrollState::default();
    _ = scroll.record_viewport(24, 120);
    scroll.scroll_by(40, false);
    assert_eq!(scroll.offset(), 40);
    assert_eq!(scroll.max_scroll(), 120);
    assert_eq!(scroll.viewport_height(), 24);

    let clamped = scroll.clamp(15);
    assert_eq!(clamped, 15);
    assert_eq!(scroll.max_scroll(), 15);

    scroll.reset();
    assert_eq!(scroll.offset(), 0);
    assert_eq!(scroll.max_scroll(), 0);
    assert_eq!(scroll.viewport_height(), 0);
}

#[test]
fn expand_state_toggles_per_entry_clears_on_global_and_maintains_index_invariants() {
    let mut expand = ExpandState::default();
    assert!(!expand.default_expanded());
    assert!(!expand.is_expanded(0));
    assert!(!expand.is_expanded(1));

    expand.toggle_entry(1);
    assert!(!expand.is_expanded(0));
    assert!(expand.is_expanded(1));

    expand.toggle_entry(1);
    assert!(!expand.is_expanded(1));

    expand.toggle_entry(0);
    expand.toggle_entry(2);
    expand.toggle_entry(4);
    expand.remove_at(2);
    assert!(expand.is_expanded(0));
    assert!(!expand.is_expanded(1));
    assert!(!expand.is_expanded(2));
    assert!(expand.is_expanded(3));
    assert!(!expand.is_expanded(4));

    expand.truncate(3);
    assert!(expand.is_expanded(0));
    assert!(!expand.is_expanded(3));

    expand.toggle_all();
    assert!(expand.default_expanded());
    assert!(expand.is_expanded(0));
    assert!(expand.is_expanded(1));

    expand.toggle_entry(1);
    assert!(expand.is_expanded(0));
    assert!(!expand.is_expanded(1));

    expand.set_default(false);
    assert!(!expand.default_expanded());
    assert!(!expand.is_expanded(0));
    assert!(!expand.is_expanded(1));

    // Focus group overrides maintain the same index invariants and clear on view transitions.
    expand.toggle_focus();
    assert_eq!(expand.view(), TranscriptViewMode::Focus);
    expand.toggle_group(1);
    expand.toggle_group(3);
    expand.toggle_group(5);
    assert!(expand.overrides().is_group_expanded(1));
    assert!(expand.overrides().is_group_expanded(3));
    assert!(expand.overrides().is_group_expanded(5));

    expand.remove_at(3);
    assert!(expand.overrides().is_group_expanded(1));
    assert!(!expand.overrides().is_group_expanded(3));
    assert!(expand.overrides().is_group_expanded(4));

    expand.truncate(4);
    assert!(expand.overrides().is_group_expanded(1));
    assert!(!expand.overrides().is_group_expanded(4));

    expand.prune_before(2);
    assert!(!expand.overrides().is_group_expanded(1));

    expand.toggle_group(2);
    assert!(expand.overrides().is_group_expanded(2));
    expand.toggle_focus();
    assert_eq!(expand.view(), TranscriptViewMode::Normal);
    assert!(!expand.overrides().is_group_expanded(2));
}
