//! Bottom-anchored and top-anchored vertical scroll state with render-time clamping.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const DEFAULT_PAGE_SCROLL_STEP: u16 = 5;
const DEFAULT_TOP_PAGE_SCROLL_STEP: u16 = 10;

/// Bottom-anchored scroll state (`0` = bottom) with interior mutability for render-time clamping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrollState {
    scroll: Cell<u16>,
    viewport_height: Cell<u16>,
    last_max_scroll: Cell<Option<u16>>,
    unread_entries: Cell<usize>,
    has_unread_stream: Cell<bool>,
}

impl ScrollState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            scroll: Cell::new(0),
            viewport_height: Cell::new(0),
            last_max_scroll: Cell::new(None),
            unread_entries: Cell::new(0),
            has_unread_stream: Cell::new(false),
        }
    }

    #[must_use]
    pub fn offset(&self) -> u16 {
        self.scroll.get()
    }

    #[must_use]
    pub fn is_scrolled_up(&self) -> bool {
        self.scroll.get() > 0
    }

    pub fn set_offset(&self, offset: u16) {
        self.scroll.set(offset);
        if offset == 0 {
            self.clear_unread();
        }
    }

    pub fn scroll_to_bottom(&self) {
        self.set_offset(0);
    }

    #[must_use]
    pub fn unread_entries(&self) -> usize {
        self.unread_entries.get()
    }

    #[must_use]
    pub fn has_unread_stream(&self) -> bool {
        self.has_unread_stream.get()
    }

    #[must_use]
    pub fn has_unread(&self) -> bool {
        self.unread_entries.get() > 0 || self.has_unread_stream.get()
    }

    pub fn clear_unread(&self) {
        self.unread_entries.set(0);
        self.has_unread_stream.set(false);
    }

    pub fn record_unread_delta(
        &self,
        prev_len: usize,
        new_len: usize,
        prev_rev: u64,
        new_rev: u64,
    ) {
        if !self.is_scrolled_up() {
            return;
        }
        if new_len > prev_len {
            self.unread_entries
                .set(self.unread_entries.get().saturating_add(new_len - prev_len));
        } else if new_rev != prev_rev {
            self.has_unread_stream.set(true);
        }
    }

    /// Last rendered viewport inner height in lines, or `0` before the first frame.
    #[must_use]
    pub fn viewport_height(&self) -> u16 {
        self.viewport_height.get()
    }

    pub fn set_viewport_height(&self, height: u16) {
        self.viewport_height.set(height);
    }

    pub fn scroll_by(&self, lines: u16, up: bool) {
        let current = self.scroll.get();
        let next = if up {
            current.saturating_add(lines)
        } else {
            current.saturating_sub(lines)
        };
        self.set_offset(next);
    }

    pub fn clamp(&self, max_scroll: u16) -> u16 {
        let clamped = self.scroll.get().min(max_scroll);
        self.set_offset(clamped);
        clamped
    }

    /// Clamps scroll against `max_scroll`, freezing the visible viewport top while
    /// `pause_auto_follow` is active so streaming tokens do not shift text under a drag selection.
    pub fn resolve_offset(&self, max_scroll: u16, pause_auto_follow: bool) -> u16 {
        if pause_auto_follow
            && let Some(prev_max) = self.last_max_scroll.get()
            && max_scroll > prev_max
        {
            let delta = max_scroll - prev_max;
            self.scroll.set(self.scroll.get().saturating_add(delta));
        }
        self.last_max_scroll.set(Some(max_scroll));
        self.clamp(max_scroll)
    }

    pub fn reset(&self) {
        self.set_offset(0);
        self.last_max_scroll.set(None);
    }

    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        let height = self.viewport_height.get();
        if height == 0 {
            DEFAULT_PAGE_SCROLL_STEP
        } else {
            height.saturating_sub(2).max(1)
        }
    }
}

/// Top-anchored vertical scroll state (`0` = top) with interior mutability for render-time
/// viewport tracking and clamping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopScrollState {
    offset: Cell<u16>,
    max_scroll: Cell<u16>,
    viewport_height: Cell<u16>,
}

impl TopScrollState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            offset: Cell::new(0),
            max_scroll: Cell::new(0),
            viewport_height: Cell::new(0),
        }
    }

    #[must_use]
    pub fn offset(&self) -> u16 {
        self.offset.get()
    }

    #[must_use]
    pub fn max_scroll(&self) -> u16 {
        self.max_scroll.get()
    }

    #[must_use]
    pub fn is_scrollable(&self) -> bool {
        self.max_scroll.get() > 0
    }

    pub fn set_offset(&self, offset: u16) {
        self.offset.set(offset);
    }

    /// Last rendered viewport inner height in lines, or `0` before the first frame.
    #[must_use]
    pub fn viewport_height(&self) -> u16 {
        self.viewport_height.get()
    }

    pub fn scroll_by(&self, lines: u16, up: bool) {
        let has_layout = self.viewport_height.get() > 0;
        let max_scroll = self.max_scroll.get();
        let current = if has_layout {
            self.offset.get().min(max_scroll)
        } else {
            self.offset.get()
        };
        let next = if up {
            current.saturating_sub(lines)
        } else {
            let next = current.saturating_add(lines);
            if has_layout {
                next.min(max_scroll)
            } else {
                next
            }
        };
        self.offset.set(next);
    }

    pub fn scroll_to_top(&self) {
        self.offset.set(0);
    }

    pub fn scroll_to_bottom(&self) {
        let target = if self.viewport_height.get() > 0 {
            self.max_scroll.get()
        } else {
            u16::MAX
        };
        self.offset.set(target);
    }

    pub fn clamp(&self, max_scroll: u16) -> u16 {
        self.max_scroll.set(max_scroll);
        let clamped = self.offset.get().min(max_scroll);
        self.offset.set(clamped);
        clamped
    }

    /// Records the rendered viewport height and maximum scroll offset, clamping and returning the
    /// effective offset.
    pub fn record_viewport(&self, viewport_height: u16, max_scroll: u16) -> u16 {
        self.viewport_height.set(viewport_height);
        self.clamp(max_scroll)
    }

    pub fn reset(&self) {
        self.offset.set(0);
        self.max_scroll.set(0);
        self.viewport_height.set(0);
    }

    #[must_use]
    pub fn page_scroll_step(&self) -> u16 {
        let height = self.viewport_height.get();
        if height == 0 {
            DEFAULT_TOP_PAGE_SCROLL_STEP
        } else {
            height.saturating_sub(2).max(1)
        }
    }

    /// Handles arrow, paging, home / end, and Vim scroll keys, returning `true` when consumed.
    pub fn handle_scroll_key(&self, key: KeyEvent) -> bool {
        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.scroll_by(1, true);
                true
            }
            (KeyCode::Down, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.scroll_by(1, false);
                true
            }
            (KeyCode::PageUp, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.scroll_by(self.page_scroll_step(), true);
                true
            }
            (KeyCode::PageDown, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.scroll_by(self.page_scroll_step(), false);
                true
            }
            (KeyCode::Home, KeyModifiers::NONE | KeyModifiers::SHIFT)
            | (KeyCode::Char('g'), KeyModifiers::NONE) => {
                self.scroll_to_top();
                true
            }
            (KeyCode::End | KeyCode::Char('G'), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.scroll_to_bottom();
                true
            }
            _ => false,
        }
    }
}
