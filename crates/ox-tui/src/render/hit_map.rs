//! Spatial hit-test regions recorded during rendering for mouse click and scroll dispatch.

use ratatui::layout::{Position, Rect};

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

/// Interactive UI target mapped to a rendered screen rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HitTarget {
    OverlaySurface,
    ConfirmButton(bool),
    SelectRow(usize),
    PaletteRow(usize),
    CompletionPopup,
    CompletionRow(usize),
    ResumeListPane,
    ResumePreviewPane,
    ResumeSessionRow(usize),
    ResumeScopeToggle,
    ResumeAction(ResumeFooterAction),
    RewindTranscriptPane,
    RewindTurn(usize),
    RewindAction(RewindFooterAction),
    TranscriptPane,
    TranscriptToggleExpand,
    AttachmentChip(usize),
    StatuslineToggleExpand,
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

    /// Returns the topmost [`HitTarget`] covering `(col, row)` in reverse painter's order.
    pub(crate) fn hit_test(&self, col: u16, row: u16) -> Option<HitTarget> {
        let pos = Position::new(col, row);
        self.regions
            .iter()
            .rev()
            .find(|region| region.area.contains(pos))
            .map(|region| region.target)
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
