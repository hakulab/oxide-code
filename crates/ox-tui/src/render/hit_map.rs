//! Spatial hit-test regions recorded during rendering for mouse click and scroll dispatch.

use ratatui::layout::{Position, Rect};

use crate::app::{CodeBlockId, DockSlot, PaneKind, SessionTarget};
use crate::input::overlay::PermissionChoice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeFooterAction {
    ToggleScope,
    CycleArchiveFilter,
    Resume,
    TogglePreview,
    Fork,
    Rename,
    ToggleArchive,
    Delete,
    Close,
    ConfirmDelete(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RewindFooterAction {
    ToggleExpand,
    Rewind,
    Fork,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginViewFooterAction {
    CycleFilter,
    Copy,
    Refresh,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskPreviewFooterAction {
    SwitchNext,
    ToggleExpand,
    Kill,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryViewerFooterAction {
    Copy,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceSlashCommand {
    Context,
    Diff,
    Effort,
    Model,
    Resume,
    Stats,
}

impl SurfaceSlashCommand {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "/context" => Some(Self::Context),
            "/diff" => Some(Self::Diff),
            "/effort" => Some(Self::Effort),
            "/model" => Some(Self::Model),
            "/resume" => Some(Self::Resume),
            "/stats" => Some(Self::Stats),
            _ => None,
        }
    }

    pub(crate) const fn command_name(self) -> &'static str {
        match self {
            Self::Context => "context",
            Self::Diff => "diff",
            Self::Effort => "effort",
            Self::Model => "model",
            Self::Resume => "resume",
            Self::Stats => "stats",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WelcomeAction {
    Model,
    Effort,
    Doctor,
    Plugin,
    Help,
    HelpSkills,
    Resume,
    Mode,
    ShellHint,
}

impl WelcomeAction {
    pub(crate) const fn slash_command(self) -> Option<&'static str> {
        match self {
            Self::Model => Some("model"),
            Self::Effort => Some("effort"),
            Self::Doctor => Some("doctor"),
            Self::Plugin => Some("plugin"),
            Self::Help => Some("help"),
            Self::HelpSkills => Some("help skill"),
            Self::Resume => Some("resume"),
            Self::Mode | Self::ShellHint => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HitTarget {
    OverlaySurface,
    ConfirmButton(bool),
    PermissionButton(PermissionChoice),
    OverlayListRow(usize),
    CompletionPopup,
    CompletionRow(usize),
    ResumePreviewPane,
    ResumeSessionRow(usize),
    ResumeChevron(usize),
    ResumeScopeToggle,
    ResumeArchiveToggle,
    ResumeAction(ResumeFooterAction),
    RewindTurn(usize),
    RewindAction(RewindFooterAction),
    PluginViewTab(usize),
    PluginViewFilter(usize),
    PluginViewBodyRegion(usize),
    PluginViewAction(PluginViewFooterAction),
    TaskPreviewAction(TaskPreviewFooterAction),
    EntryViewerAction(EntryViewerFooterAction),
    TranscriptPane,
    JumpToBottom,
    WelcomeSession(usize),
    WelcomeAction(WelcomeAction),
    DockPane(DockSlot),
    DockTab { slot: DockSlot, pane: PaneKind },
    DockClose(DockSlot),
    DockDivider(DockSlot),
    AgentRow(usize),
    SideChatJumpToBottom,
    DiffFileRow(usize),
    DiffScopeToggle,
    TranscriptToggleEntry(usize),
    TranscriptToggleFocusGroup(usize),
    TranscriptShowAll(usize),
    CodeBlockCopy(usize),
    TaskChip(usize),
    TaskFinishedToggle,
    NoticeBar,
    SessionModeBadge,
    SessionBreadcrumbRoot,
    FocusPendingPermission(SessionTarget),
    StatuslineCommand(SurfaceSlashCommand),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HitRegion {
    pub(crate) area: Rect,
    pub(crate) target: HitTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeBlockHit {
    pub(crate) id: CodeBlockId,
    pub(crate) code: String,
}

/// Painter's-order hit regions (later entries win hit-testing).
#[derive(Debug, Clone, Default)]
pub(crate) struct HitMap {
    regions: Vec<HitRegion>,
    selectable_regions: Vec<Rect>,
    code_blocks: Vec<CodeBlockHit>,
}

impl HitMap {
    pub(crate) fn clear(&mut self) {
        self.regions.clear();
        self.selectable_regions.clear();
        self.code_blocks.clear();
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    /// Ignores zero-width or zero-height rectangles.
    pub(crate) fn push(&mut self, area: Rect, target: HitTarget) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        self.regions.push(HitRegion { area, target });
    }

    /// Records a selectable content region (excluding borders and dividers), ignoring empty rects.
    pub(crate) fn push_selectable(&mut self, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        self.selectable_regions.push(area);
    }

    /// Records a 1-row region at `(col_offset, row_offset)` relative to and clipped to `area`.
    pub(crate) fn push_row_span(
        &mut self,
        area: Rect,
        row_offset: usize,
        col_offset: usize,
        width: usize,
        target: HitTarget,
    ) {
        if let Some(rect) = clipped_row_span(area, row_offset, col_offset, width) {
            self.push(rect, target);
        }
    }

    /// Records a clickable copy button for a fenced code block with its identity and text.
    pub(crate) fn push_code_block_copy(
        &mut self,
        area: Rect,
        row_offset: usize,
        col_offset: usize,
        width: usize,
        id: CodeBlockId,
        code: String,
    ) {
        let Some(rect) = clipped_row_span(area, row_offset, col_offset, width) else {
            return;
        };
        let idx = self.code_blocks.len();
        self.code_blocks.push(CodeBlockHit { id, code });
        self.push(rect, HitTarget::CodeBlockCopy(idx));
    }

    /// Records `local` in `area`-relative coordinates, clipped to `area`.
    pub(crate) fn push_local(&mut self, area: Rect, local: Rect, target: HitTarget) {
        if let Some(rect) = clipped_local(area, local) {
            self.push(rect, target);
        }
    }

    pub(crate) fn code_block(&self, idx: usize) -> Option<&CodeBlockHit> {
        self.code_blocks.get(idx)
    }

    /// Returns the innermost registered selectable region enclosing `(col, row)`.
    pub(crate) fn selectable_region_at(&self, col: u16, row: u16) -> Option<Rect> {
        let pos = Position::new(col, row);
        self.selectable_regions
            .iter()
            .rev()
            .copied()
            .find(|area| area.contains(pos))
    }

    pub(crate) fn hit_test(&self, col: u16, row: u16) -> Option<HitTarget> {
        self.hit_test_matching(col, row, |_| true)
    }

    pub(crate) fn hit_test_matching<F>(&self, col: u16, row: u16, predicate: F) -> Option<HitTarget>
    where
        F: Fn(&HitTarget) -> bool,
    {
        let pos = Position::new(col, row);
        self.regions
            .iter()
            .rev()
            .find(|region| region.area.contains(pos) && predicate(&region.target))
            .map(|region| region.target.clone())
    }

    pub(crate) fn dock_slot_at(&self, col: u16, row: u16) -> Option<DockSlot> {
        self.hit_test_matching(col, row, |t| matches!(t, HitTarget::DockPane(_)))
            .and_then(|t| match t {
                HitTarget::DockPane(slot) => Some(slot),
                _ => None,
            })
    }
}

fn clipped_row_span(
    area: Rect,
    row_offset: usize,
    col_offset: usize,
    width: usize,
) -> Option<Rect> {
    let x = u16::try_from(col_offset).ok()?;
    let y = u16::try_from(row_offset).ok()?;
    let w = u16::try_from(width).unwrap_or(u16::MAX);
    clipped_local(area, Rect::new(x, y, w, 1))
}

fn clipped_local(area: Rect, local: Rect) -> Option<Rect> {
    if local.x >= area.width || local.y >= area.height || local.width == 0 || local.height == 0 {
        return None;
    }
    let rect = Rect::new(
        area.x.saturating_add(local.x),
        area.y.saturating_add(local.y),
        local.width,
        local.height,
    )
    .intersection(area);
    (rect.width > 0 && rect.height > 0).then_some(rect)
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
        hits.push(Rect::new(0, 0, 40, 20), HitTarget::ResumePreviewPane);
        hits.push(Rect::new(2, 4, 36, 2), HitTarget::ResumeSessionRow(2));
        hits.push(Rect::new(10, 4, 8, 1), HitTarget::ConfirmButton(true));

        let topmost_at_button = hits.hit_test(12, 4);
        let topmost_at_row = hits.hit_test(4, 5);
        let topmost_at_pane = hits.hit_test(1, 1);
        let outside = hits.hit_test(40, 20);
        let enclosing_pane = hits.hit_test_matching(12, 4, |target| {
            matches!(target, HitTarget::ResumePreviewPane)
        });
        let enclosing_row = hits.hit_test_matching(12, 4, |target| {
            matches!(target, HitTarget::ResumeSessionRow(_))
        });
        let unmatched =
            hits.hit_test_matching(12, 4, |target| matches!(target, HitTarget::TranscriptPane));

        assert_eq!(topmost_at_button, Some(HitTarget::ConfirmButton(true)));
        assert_eq!(topmost_at_row, Some(HitTarget::ResumeSessionRow(2)));
        assert_eq!(topmost_at_pane, Some(HitTarget::ResumePreviewPane));
        assert_eq!(outside, None);
        assert_eq!(enclosing_pane, Some(HitTarget::ResumePreviewPane));
        assert_eq!(enclosing_row, Some(HitTarget::ResumeSessionRow(2)));
        assert_eq!(unmatched, None);
    }

    #[test]
    fn selectable_region_at_prefers_innermost_and_clears() {
        let mut hits = HitMap::default();
        let outer = Rect::new(0, 0, 40, 20);
        let inner = Rect::new(2, 2, 30, 10);

        hits.push_selectable(Rect::new(0, 0, 0, 5));
        hits.push_selectable(outer);
        hits.push_selectable(inner);

        assert_eq!(hits.selectable_region_at(5, 5), Some(inner));
        assert_eq!(hits.selectable_region_at(1, 1), Some(outer));
        assert_eq!(hits.selectable_region_at(40, 20), None);

        hits.clear();
        assert_eq!(hits.selectable_region_at(5, 5), None);
    }
}
