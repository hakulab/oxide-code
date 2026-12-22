//! Notice center and transient timer helpers for [`App`].

use std::time::{Duration, Instant};

use super::App;
use super::types::{
    CODE_BLOCK_COPIED_TTL, CodeBlockId, CodeBlockSurface, CopiedCodeBlock, FullscreenMode,
    FullscreenNotice, PendingQuit, QUIT_CONFIRM_WINDOW, QuitConfirmKey,
};
use crate::notices::{Notice, NoticeAction, NoticeCenter, NoticeSeverity};

const QUIT_PENDING_NOTICE_KEY: &str = "quit.pending";

impl App {
    #[must_use]
    pub const fn quit_confirm_hint(&self) -> Option<&'static str> {
        match self.pending_quit {
            Some(pending) => Some(pending.key.hint_text()),
            None => None,
        }
    }

    #[must_use]
    pub fn quit_confirm_remaining(&self, now: Instant) -> Option<Duration> {
        self.pending_quit.map(|pending| {
            QUIT_CONFIRM_WINDOW.saturating_sub(now.saturating_duration_since(pending.armed_at))
        })
    }

    pub fn expire_pending_quit(&mut self, now: Instant) -> bool {
        if let Some(pending) = self.pending_quit
            && now.saturating_duration_since(pending.armed_at) >= QUIT_CONFIRM_WINDOW
        {
            _ = self.clear_pending_quit_at(now);
            return true;
        }
        false
    }

    pub fn clear_pending_quit(&mut self) {
        let now = self.task_clock_now();
        _ = self.clear_pending_quit_at(now);
    }

    pub(super) fn clear_pending_quit_at(&mut self, now: Instant) -> bool {
        let had_quit = self.pending_quit.take().is_some();
        let removed_notice = self.notices.remove_at(QUIT_PENDING_NOTICE_KEY, now);
        had_quit || removed_notice
    }

    pub(super) fn arm_pending_quit(&mut self, key: QuitConfirmKey, now: Instant) {
        self.pending_quit = Some(PendingQuit { key, armed_at: now });
        self.notices.upsert_at(
            Notice::new(
                QUIT_PENDING_NOTICE_KEY,
                NoticeSeverity::Warn,
                key.hint_text(),
            )
            .with_urgent(true)
            .transient_until(now + QUIT_CONFIRM_WINDOW),
            now,
        );
    }

    #[must_use]
    pub const fn notices(&self) -> &NoticeCenter {
        &self.notices
    }

    pub const fn notices_mut(&mut self) -> &mut NoticeCenter {
        &mut self.notices
    }

    pub(crate) fn push_notice(
        &mut self,
        key: &'static str,
        severity: NoticeSeverity,
        message: impl Into<String>,
    ) {
        self.upsert_notice(Notice::new(key, severity, message).queued());
    }

    pub(crate) fn upsert_notice(&mut self, notice: Notice) {
        let now = self.task_clock_now();
        self.notices.upsert_at(notice, now);
    }

    pub(crate) fn remove_notice(&mut self, key: &str) {
        let now = self.task_clock_now();
        _ = self.notices.remove_at(key, now);
    }

    pub(crate) fn remove_notice_prefix(&mut self, prefix: &str) {
        let now = self.task_clock_now();
        _ = self.notices.remove_prefix_at(prefix, now);
    }

    pub fn prune_expired_notices(&mut self, now: Instant) -> bool {
        let pruned_bar = self.notices.prune_expired(now);
        let pruned_fullscreen = self
            .fullscreen_notice
            .as_ref()
            .is_some_and(|notice| self.fullscreen.is_none() || now >= notice.expires_at);
        if pruned_fullscreen {
            self.fullscreen_notice = None;
        }
        pruned_bar || pruned_fullscreen
    }

    #[must_use]
    pub fn fullscreen_notice(&self) -> Option<&FullscreenNotice> {
        self.fullscreen
            .as_ref()
            .and(self.fullscreen_notice.as_ref())
    }

    pub fn set_fullscreen_notice(
        &mut self,
        severity: NoticeSeverity,
        message: impl Into<String>,
        duration: Duration,
    ) {
        let now = self.task_clock_now();
        self.set_fullscreen_notice_at(severity, message, duration, now);
    }

    pub fn set_fullscreen_notice_at(
        &mut self,
        severity: NoticeSeverity,
        message: impl Into<String>,
        duration: Duration,
        now: Instant,
    ) {
        let Some(mode) = self.fullscreen.as_mut() else {
            return;
        };
        match mode {
            FullscreenMode::Resume(state) => state.notice = None,
            FullscreenMode::TaskPreview(state) => state.notice = None,
            FullscreenMode::Rewind(_) | FullscreenMode::PluginView(_) => {}
        }
        self.fullscreen_notice = Some(FullscreenNotice {
            severity,
            message: message.into(),
            expires_at: now + duration,
        });
    }

    pub fn clear_fullscreen_notice(&mut self) {
        self.fullscreen_notice = None;
    }

    pub fn mark_code_block_copied(&mut self, block: CodeBlockId) {
        let now = self.task_clock_now();
        self.mark_code_block_copied_at(block, now);
    }

    pub fn mark_code_block_copied_at(&mut self, block: CodeBlockId, now: Instant) {
        self.copied_code_block = Some(CopiedCodeBlock {
            block,
            expires_at: now + CODE_BLOCK_COPIED_TTL,
        });
    }

    #[must_use]
    pub fn copied_code_block(&self) -> Option<CodeBlockId> {
        self.copied_code_block.map(|state| state.block)
    }

    #[must_use]
    pub fn copied_code_block_expiry(&self) -> Option<Instant> {
        self.copied_code_block.map(|state| state.expires_at)
    }

    pub fn expire_copied_code_block(&mut self, now: Instant) -> bool {
        let expired = self
            .copied_code_block
            .is_some_and(|state| now >= state.expires_at);
        if expired {
            self.copied_code_block = None;
        }
        expired
    }

    pub(super) fn clear_copied_code_block_for(&mut self, surface: CodeBlockSurface) {
        if self
            .copied_code_block
            .is_some_and(|state| state.block.surface == surface)
        {
            self.copied_code_block = None;
        }
    }

    #[must_use]
    pub fn next_notice_expiry(&self) -> Option<Instant> {
        let bar = self.notices.next_expiry();
        let fullscreen = self.fullscreen_notice().map(|notice| notice.expires_at);
        match (bar, fullscreen) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    #[must_use]
    pub(crate) fn next_transient_expiry(&self, now: Instant) -> Option<Instant> {
        [
            self.next_notice_expiry(),
            self.quit_confirm_remaining(now)
                .map(|remaining| now + remaining),
            self.copied_code_block_expiry(),
            self.permission_guard_expiry(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn expire_transients(&mut self, now: Instant) -> bool {
        let expired_quit = self.expire_pending_quit(now);
        let expired_notices = self.prune_expired_notices(now);
        let expired_copied = self.expire_copied_code_block(now);
        let expired_permission_guard = self.expire_permission_guard(now);
        expired_quit || expired_notices || expired_copied || expired_permission_guard
    }

    pub(super) fn handle_notice_bar_click(&mut self, now: Instant) {
        let Some(action) = self.notices.primary().map(|notice| notice.action) else {
            return;
        };
        match action {
            NoticeAction::OpenPluginStatus => {
                self.open_plugin_status_overlay();
            }
            NoticeAction::Dismiss => {
                _ = self.notices.dismiss_primary_at(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crossterm::event::KeyCode;
    use ox_core::test_support::SessionSeed;

    use crate::app::{FullscreenMode, TaskId, TaskPreviewState};
    use crate::notices::NoticeSeverity;
    use crate::test_support::{key, test_app, test_app_with_sessions, type_text};

    #[test]
    fn set_fullscreen_notice_clears_inline_resume_and_task_preview_notices() {
        let (mut resume_app, _store) =
            test_app_with_sessions([SessionSeed::new("s-1").working_dir("/repo/ox")]);
        resume_app = resume_app.with_cwd("/repo/ox").with_session_id("s-1");
        type_text(&mut resume_app, "/resume");
        assert_eq!(resume_app.handle_key(key(KeyCode::Enter)), None);
        if let Some(FullscreenMode::Resume(state)) = resume_app.fullscreen_mut() {
            state.notice = Some("stale inline resume notice".into());
        } else {
            panic!("expected FullscreenMode::Resume");
        }

        resume_app.set_fullscreen_notice(
            NoticeSeverity::Info,
            "Mouse capture: off",
            Duration::from_secs(5),
        );

        match resume_app.fullscreen() {
            Some(FullscreenMode::Resume(state)) => assert_eq!(state.notice, None),
            other => panic!("expected FullscreenMode::Resume, got {other:?}"),
        }
        assert_eq!(
            resume_app.fullscreen_notice().map(|n| n.message.as_str()),
            Some("Mouse capture: off")
        );

        let mut task_app = test_app();
        task_app.set_fullscreen(FullscreenMode::TaskPreview(TaskPreviewState {
            task_id: TaskId::Subagent("agent-1".into()),
            scroll: crate::app::ScrollState::default(),
            expand: crate::app::ExpandState::default(),
            message_draft: None,
            message_cursor: 0,
            notice: Some("stale inline task notice".into()),
        }));

        task_app.set_fullscreen_notice(
            NoticeSeverity::Error,
            "Failed to disable mouse capture",
            Duration::from_secs(5),
        );

        match task_app.fullscreen() {
            Some(FullscreenMode::TaskPreview(state)) => assert_eq!(state.notice, None),
            other => panic!("expected FullscreenMode::TaskPreview, got {other:?}"),
        }
        assert_eq!(
            task_app.fullscreen_notice().map(|n| n.message.as_str()),
            Some("Failed to disable mouse capture")
        );
    }
}
