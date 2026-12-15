//! Spatial hit-test regions recorded during rendering for mouse click and scroll dispatch.

use ratatui::layout::{Position, Rect};

use crate::input::overlay::PermissionChoice;

/// Clickable footer actions in the fullscreen `/resume` session picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeFooterAction {
    ToggleScope,
    Resume,
    TogglePreview,
    Fork,
    Rename,
    Delete,
    Close,
    ConfirmDelete(bool),
}

/// Clickable footer actions in fullscreen `/rewind` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RewindFooterAction {
    ToggleExpand,
    Rewind,
    Fork,
    Cancel,
}

/// Clickable footer actions in fullscreen plugin view mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginViewFooterAction {
    CycleFilter,
    Refresh,
    Close,
}

/// Clickable footer actions in fullscreen subagent preview mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubagentPreviewFooterAction {
    SwitchNext,
    ToggleExpand,
    Message,
    Kill,
    Close,
}

/// Interactive UI target mapped to a rendered screen rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HitTarget {
    OverlaySurface,
    ConfirmButton(bool),
    PermissionChoice(PermissionChoice),
    SelectRow(usize),
    PaletteRow(usize),
    CompletionPopup,
    CompletionRow(usize),
    ResumeListPane,
    ResumePreviewPane,
    ResumeSessionRow(usize),
    ResumeChevron(usize),
    ResumeScopeToggle,
    ResumeAction(ResumeFooterAction),
    RewindTranscriptPane,
    RewindTurn(usize),
    RewindAction(RewindFooterAction),
    PluginViewBodyPane,
    PluginViewTab(usize),
    PluginViewFilter(usize),
    PluginViewAction(PluginViewFooterAction),
    SubagentPreviewBodyPane,
    SubagentPreviewAction(SubagentPreviewFooterAction),
    TranscriptPane,
    SideChatPane,
    TranscriptToggleExpand,
    AttachmentChip(usize),
    SubagentChip(usize),
}

/// A single interactive screen region paired with its [`HitTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HitRegion {
    pub(crate) area: Rect,
    pub(crate) target: HitTarget,
}

/// Painter's-order collection of [`HitRegion`]s populated on every rendered frame.
#[derive(Debug, Default, Clone)]
pub(crate) struct HitMap {
    regions: Vec<HitRegion>,
}

impl HitMap {
    /// Removes all recorded regions while preserving allocated capacity.
    pub(crate) fn clear(&mut self) {
        self.regions.clear();
    }

    /// Returns `true` when no regions have been recorded (for example before the first frame).
    pub(crate) fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    /// Records a hit region in painter's order, ignoring zero-width or zero-height rectangles.
    pub(crate) fn push(&mut self, area: Rect, target: HitTarget) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        self.regions.push(HitRegion { area, target });
    }

    /// Records a single-row hit region at `(col_offset, row_offset)` relative to `area`, clipped
    /// to `area`.
    pub(crate) fn push_row_span(
        &mut self,
        area: Rect,
        row_offset: usize,
        col_offset: usize,
        width: usize,
        target: HitTarget,
    ) {
        if row_offset >= usize::from(area.height)
            || col_offset >= usize::from(area.width)
            || width == 0
        {
            return;
        }
        let rect = Rect::new(
            area.x
                .saturating_add(u16::try_from(col_offset).unwrap_or(u16::MAX)),
            area.y
                .saturating_add(u16::try_from(row_offset).unwrap_or(u16::MAX)),
            u16::try_from(width).unwrap_or(u16::MAX),
            1,
        )
        .intersection(area);
        self.push(rect, target);
    }

    /// Returns the topmost [`HitTarget`] covering `(col, row)` in reverse painter's order.
    pub(crate) fn hit_test(&self, col: u16, row: u16) -> Option<HitTarget> {
        self.hit_test_matching(col, row, |_| true)
    }

    /// Returns the topmost [`HitTarget`] covering `(col, row)` that satisfies `predicate`.
    pub(crate) fn hit_test_matching<F>(&self, col: u16, row: u16, predicate: F) -> Option<HitTarget>
    where
        F: Fn(&HitTarget) -> bool,
    {
        let pos = Position::new(col, row);
        self.regions
            .iter()
            .rev()
            .find(|region| region.area.contains(pos) && predicate(&region.target))
            .map(|region| region.target)
    }
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;

    use super::{HitMap, HitTarget};

    #[test]
    fn empty_hit_map_returns_none_and_ignores_zero_sized_rects() {
        let mut hits = HitMap::default();

        assert!(hits.is_empty());
        assert_eq!(hits.hit_test(0, 0), None);
        assert_eq!(hits.hit_test_matching(0, 0, |_| true), None);

        hits.push(Rect::new(2, 3, 0, 4), HitTarget::TranscriptPane);
        hits.push(Rect::new(2, 3, 4, 0), HitTarget::OverlaySurface);
        hits.push(Rect::new(0, 0, 0, 0), HitTarget::CompletionPopup);

        assert!(hits.is_empty());
        assert_eq!(hits.hit_test(2, 3), None);

        hits.push(Rect::new(1, 1, 5, 3), HitTarget::TranscriptPane);
        assert!(!hits.is_empty());
        assert_eq!(hits.hit_test(1, 1), Some(HitTarget::TranscriptPane));

        hits.clear();
        assert!(hits.is_empty());
        assert_eq!(hits.hit_test(1, 1), None);
    }

    #[test]
    fn hit_test_prefers_later_child_while_hit_test_matching_finds_enclosing_pane() {
        let mut hits = HitMap::default();
        hits.push(Rect::new(0, 0, 40, 20), HitTarget::ResumeListPane);
        hits.push(Rect::new(2, 4, 36, 2), HitTarget::ResumeSessionRow(2));
        hits.push(Rect::new(10, 4, 8, 1), HitTarget::ConfirmButton(true));

        let topmost_at_button = hits.hit_test(12, 4);
        let topmost_at_row = hits.hit_test(4, 5);
        let topmost_at_pane = hits.hit_test(1, 1);
        let outside = hits.hit_test(40, 20);
        let enclosing_pane =
            hits.hit_test_matching(12, 4, |target| matches!(target, HitTarget::ResumeListPane));
        let enclosing_row = hits.hit_test_matching(12, 4, |target| {
            matches!(target, HitTarget::ResumeSessionRow(_))
        });
        let unmatched =
            hits.hit_test_matching(12, 4, |target| matches!(target, HitTarget::TranscriptPane));

        assert_eq!(topmost_at_button, Some(HitTarget::ConfirmButton(true)));
        assert_eq!(topmost_at_row, Some(HitTarget::ResumeSessionRow(2)));
        assert_eq!(topmost_at_pane, Some(HitTarget::ResumeListPane));
        assert_eq!(outside, None);
        assert_eq!(enclosing_pane, Some(HitTarget::ResumeListPane));
        assert_eq!(enclosing_row, Some(HitTarget::ResumeSessionRow(2)));
        assert_eq!(unmatched, None);
    }
}
