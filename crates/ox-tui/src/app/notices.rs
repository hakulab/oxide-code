//! Notice center and transient timer helpers for [`App`].

use std::time::{Duration, Instant};

use super::App;
use super::types::{
    CODE_BLOCK_COPIED_TTL, CodeBlockId, CodeBlockSurface, CopiedCodeBlock, DETACH_CONFIRM_WINDOW,
    FullscreenMode, FullscreenNotice, NoticeSurface, PendingQuit, QUIT_CONFIRM_WINDOW,
    QuitConfirmKey,
};
use crate::input::keymap::KeyChord;
use crate::notices::{
    DEFAULT_TOAST_DURATION, Notice, NoticeAction, NoticeCenter, NoticeLifetime, NoticeSeverity,
    epoch_ms_to_instant,
};

const QUIT_PENDING_NOTICE_KEY: &str = "quit.pending";
const DETACH_PENDING_NOTICE_KEY: &str = "detach.pending";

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

    pub(super) fn clear_pending_quit_at(&mut self, now: Instant) -> bool {
        let had_quit = self.pending_quit.take().is_some();
        let removed_notice = self.notices.remove_at(QUIT_PENDING_NOTICE_KEY, now);
        had_quit || removed_notice
    }

    pub(super) fn take_pending_quit_at(&mut self, now: Instant) -> Option<PendingQuit> {
        let pending = self.pending_quit.take();
        _ = self.notices.remove_at(QUIT_PENDING_NOTICE_KEY, now);
        pending.filter(|p| now.saturating_duration_since(p.armed_at) < QUIT_CONFIRM_WINDOW)
    }

    #[must_use]
    pub fn unfinished_work_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.is_manual_compacting() {
            parts.push("compaction in progress".to_owned());
        } else {
            if self.is_busy() {
                parts.push("an active turn".to_owned());
            }
            if self.active_session().pending_compact.is_some() {
                parts.push("a queued compaction".to_owned());
            }
        }
        let queued = self.pending_steering().len()
            + usize::from(self.sessions.root().pending_submit.is_some());
        if queued > 0 {
            let noun = crate::pluralize(queued, "message", "messages");
            parts.push(format!("{queued} queued {noun}"));
        }
        let tasks = self.active_task_count();
        if tasks > 0 {
            let noun = crate::pluralize(tasks, "task", "tasks");
            parts.push(format!("{tasks} background {noun}"));
        }
        let perms = usize::from(
            self.permissions
                .active
                .as_ref()
                .is_some_and(|(_, req)| !req.is_cancelled()),
        ) + self
            .permissions
            .queued
            .iter()
            .filter(|req| !req.is_cancelled())
            .count();
        if perms > 0 {
            let noun = crate::pluralize(perms, "prompt", "prompts");
            parts.push(format!("{perms} pending permission {noun}"));
        }
        join_human_list(&parts)
    }

    pub(super) fn arm_pending_quit(&mut self, key: QuitConfirmKey, now: Instant) {
        self.pending_quit = Some(PendingQuit { key, armed_at: now });
        let message = match self.unfinished_work_summary() {
            Some(summary) => {
                let key_label = key.label();
                format!("Unfinished work ({summary}). Press {key_label} again to cancel and exit")
            }
            None => key.hint_text().to_owned(),
        };
        self.notices.upsert_at(
            Notice::new(QUIT_PENDING_NOTICE_KEY, NoticeSeverity::Warn, message)
                .with_urgent(true)
                .transient_until(now + QUIT_CONFIRM_WINDOW),
            now,
        );
    }

    pub(super) fn arm_pending_detach_notice(
        &mut self,
        pressed: KeyChord,
        next: KeyChord,
        esc_cancels: bool,
        now: Instant,
    ) {
        let message = if next == pressed {
            format!("Press {pressed} again to move running task to background")
        } else {
            format!("Press {next} to move running task to background")
        };
        let mut notice = Notice::new(DETACH_PENDING_NOTICE_KEY, NoticeSeverity::Info, message)
            .with_urgent(true)
            .transient_until(now + DETACH_CONFIRM_WINDOW);
        if esc_cancels {
            notice = notice.with_action_hint("Esc to cancel");
        }
        self.notices.upsert_at(notice, now);
    }

    pub(super) fn clear_pending_detach_notice_at(&mut self, now: Instant) -> bool {
        self.notices.remove_at(DETACH_PENDING_NOTICE_KEY, now)
    }

    pub(super) fn clear_pending_chord_at(&mut self, now: Instant) {
        self.pending_chord = None;
        _ = self.clear_pending_detach_notice_at(now);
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

    pub(crate) fn notify_active_surface(&mut self, notice: Notice) {
        let surface = if self.fullscreen.is_some() {
            Some(NoticeSurface::Fullscreen)
        } else if self.is_resume_focused() {
            Some(NoticeSurface::Sessions)
        } else if self.is_plugin_view_focused() {
            Some(NoticeSurface::PluginView)
        } else {
            None
        };
        if let Some(surface) = surface {
            let now = self.task_clock_now();
            let duration = match notice.lifetime {
                NoticeLifetime::Queued { duration } => duration,
                NoticeLifetime::Transient { expires_at } => {
                    expires_at.saturating_duration_since(now)
                }
                NoticeLifetime::Persistent => DEFAULT_TOAST_DURATION,
            };
            _ = self.notices.remove_at(&notice.key, now);
            self.set_fullscreen_notice_for_at(
                surface,
                notice.severity,
                notice.message,
                duration,
                now,
            );
        } else {
            self.upsert_notice(notice);
        }
    }

    pub(crate) fn apply_keyed_notice(
        &mut self,
        key: impl Into<String>,
        severity: NoticeSeverity,
        message: Option<&str>,
        started_at_ms: Option<i64>,
    ) {
        let key = key.into();
        let Some(message) = message.map(str::trim).filter(|msg| !msg.is_empty()) else {
            self.remove_notice(&key);
            return;
        };
        let started_at = started_at_ms
            .map(|ms| epoch_ms_to_instant(ms, self.wall_clock_now_ms(), self.task_clock_now()));
        self.upsert_notice(
            Notice::new(key, severity, message.to_owned()).with_started_at(started_at),
        );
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
        let pruned_fullscreen = self.fullscreen_notice.as_ref().is_some_and(|notice| {
            !self.is_notice_surface_open(notice.surface) || now >= notice.expires_at
        });
        if pruned_fullscreen {
            self.fullscreen_notice = None;
        }
        pruned_bar || pruned_fullscreen
    }

    #[must_use]
    fn is_notice_surface_open(&self, surface: NoticeSurface) -> bool {
        match surface {
            NoticeSurface::Fullscreen => self.fullscreen.is_some(),
            NoticeSurface::Sessions => self.is_resume_picker_open(),
            NoticeSurface::PluginView => self.is_plugin_view_open(),
        }
    }

    #[must_use]
    fn active_notice_surface(&self) -> Option<NoticeSurface> {
        if self.fullscreen.is_some() {
            Some(NoticeSurface::Fullscreen)
        } else if self.is_resume_focused() {
            Some(NoticeSurface::Sessions)
        } else if self.is_plugin_view_focused() {
            Some(NoticeSurface::PluginView)
        } else if self.is_resume_picker_open() {
            Some(NoticeSurface::Sessions)
        } else if self.is_plugin_view_open() {
            Some(NoticeSurface::PluginView)
        } else {
            None
        }
    }

    pub fn fullscreen_notice(&self) -> Option<&FullscreenNotice> {
        self.fullscreen_notice
            .as_ref()
            .filter(|notice| self.is_notice_surface_open(notice.surface))
    }

    pub(crate) fn fullscreen_notice_for(
        &self,
        surface: NoticeSurface,
    ) -> Option<&FullscreenNotice> {
        self.fullscreen_notice
            .as_ref()
            .filter(|notice| notice.surface == surface && self.is_notice_surface_open(surface))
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
        let Some(surface) = self.active_notice_surface() else {
            return;
        };
        self.set_fullscreen_notice_for_at(surface, severity, message, duration, now);
    }

    pub(crate) fn set_fullscreen_notice_for_at(
        &mut self,
        surface: NoticeSurface,
        severity: NoticeSeverity,
        message: impl Into<String>,
        duration: Duration,
        now: Instant,
    ) {
        if !self.is_notice_surface_open(surface) {
            return;
        }
        match surface {
            NoticeSurface::Fullscreen => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut() {
                    state.notice = None;
                }
            }
            NoticeSurface::Sessions => {
                if let Some(state) = self.resume.as_mut() {
                    state.notice = None;
                }
            }
            NoticeSurface::PluginView => {}
        }
        self.fullscreen_notice = Some(FullscreenNotice {
            surface,
            severity,
            message: message.into(),
            expires_at: now + duration,
        });
    }

    pub fn clear_fullscreen_notice(&mut self) {
        self.fullscreen_notice = None;
    }

    pub(crate) fn clear_fullscreen_notice_for(&mut self, surface: NoticeSurface) {
        if self
            .fullscreen_notice
            .as_ref()
            .is_some_and(|notice| notice.surface == surface)
        {
            self.fullscreen_notice = None;
        }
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
            self.pending_chord
                .as_ref()
                .map(|pending| pending.started_at + pending.timeout),
            self.copied_code_block_expiry(),
            self.permission_guard_expiry(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn expire_transients(&mut self, now: Instant) -> bool {
        let expired_quit = self.expire_pending_quit(now);
        let (expired_chord, chord_action) = self.expire_pending_chord_at(now);
        if let Some(action) = chord_action {
            self.pending_actions.push_back(action);
        }
        let expired_notices = self.prune_expired_notices(now);
        let expired_copied = self.expire_copied_code_block(now);
        let expired_permission_guard = self.expire_permission_guard(now);
        expired_quit
            || expired_chord
            || expired_notices
            || expired_copied
            || expired_permission_guard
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

fn join_human_list(parts: &[String]) -> Option<String> {
    match parts {
        [] => None,
        [only] => Some(only.clone()),
        [first, second] => Some(format!("{first} and {second}")),
        [head @ .., last] => {
            let prefix = head.join(", ");
            Some(format!("{prefix}, and {last}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crossterm::event::{KeyCode, KeyEvent};
    use ox_core::message::Message;
    use ox_core::test_support::SessionSeed;

    use crate::app::{App, ExpandState, FullscreenMode, ScrollState, TaskId, TaskPreviewState};
    use crate::notices::{DEFAULT_TOAST_DURATION, Notice, NoticeSeverity};
    use crate::test_support::{ctrl, key, test_app, test_app_with_sessions, type_text};

    #[test]
    fn notify_active_surface_routes_between_notice_center_and_fullscreen() {
        let mut app = test_app();

        app.set_fullscreen_notice(
            NoticeSeverity::Info,
            "ignored outside fullscreen",
            Duration::from_secs(5),
        );
        assert!(
            app.fullscreen_notice().is_none(),
            "set_fullscreen_notice must be a no-op outside fullscreen mode"
        );

        app.notify_active_surface(
            Notice::new(
                "tui.mouse_capture",
                NoticeSeverity::Info,
                "Mouse capture: on",
            )
            .queued(),
        );
        app.notify_active_surface(
            Notice::new("other.notice", NoticeSeverity::Warn, "Unrelated notice").queued(),
        );

        let bar_notice = app
            .notices()
            .get("tui.mouse_capture")
            .expect("normal-mode notice should route to NoticeCenter");
        assert_eq!(bar_notice.severity, NoticeSeverity::Info);
        assert_eq!(bar_notice.message, "Mouse capture: on");
        assert!(app.notices().get("other.notice").is_some());
        assert!(app.fullscreen_notice().is_none());

        app.set_fullscreen(FullscreenMode::TaskPreview(TaskPreviewState {
            task_id: TaskId::Plugin {
                plugin_name: "tools".into(),
                task_id: "bg-1".into(),
            },
            scroll: ScrollState::default(),
            expand: ExpandState::default(),
            notice: None,
        }));

        app.notify_active_surface(
            Notice::new(
                "tui.mouse_capture",
                NoticeSeverity::Error,
                "Mouse capture: failed",
            )
            .queued(),
        );

        assert!(
            app.notices().get("tui.mouse_capture").is_none(),
            "fullscreen notify_active_surface must remove stale normal-mode notice for the same key"
        );
        assert!(
            app.notices().get("other.notice").is_some(),
            "fullscreen notify_active_surface must keep unrelated normal-mode notices"
        );
        let fs_notice = app
            .fullscreen_notice()
            .expect("fullscreen notify_active_surface should set fullscreen notice");
        assert_eq!(fs_notice.severity, NoticeSeverity::Error);
        assert_eq!(fs_notice.message, "Mouse capture: failed");
    }

    #[test]
    fn notify_active_surface_maps_transient_and_persistent_lifetimes_in_fullscreen() {
        let mut rewind_app = test_app().with_messages(vec![Message::user("hello")]);
        type_text(&mut rewind_app, "/rewind");
        assert_eq!(rewind_app.handle_key(key(KeyCode::Enter)), None);
        assert!(matches!(
            rewind_app.fullscreen(),
            Some(FullscreenMode::Rewind(_))
        ));

        let now = rewind_app.task_clock_now();
        let transient_expiry = now + Duration::from_secs(12);
        rewind_app.notify_active_surface(
            Notice::new(
                "tui.transient",
                NoticeSeverity::Warn,
                "Transient fullscreen",
            )
            .transient_until(transient_expiry),
        );
        let transient = rewind_app
            .fullscreen_notice()
            .expect("transient notice should route to fullscreen notice");
        assert_eq!(transient.severity, NoticeSeverity::Warn);
        assert_eq!(transient.message, "Transient fullscreen");
        assert!(
            transient.expires_at >= transient_expiry
                && transient.expires_at <= transient_expiry + Duration::from_secs(1),
            "transient fullscreen notice should preserve remaining TTL"
        );

        let before_persistent = rewind_app.task_clock_now();
        rewind_app.notify_active_surface(Notice::new(
            "tui.persistent",
            NoticeSeverity::Info,
            "Persistent fullscreen",
        ));
        let persistent = rewind_app
            .fullscreen_notice()
            .expect("persistent notice should route to fullscreen notice");
        assert_eq!(persistent.message, "Persistent fullscreen");
        assert!(
            persistent.expires_at >= before_persistent + DEFAULT_TOAST_DURATION
                && persistent.expires_at
                    <= before_persistent + DEFAULT_TOAST_DURATION + Duration::from_secs(1),
            "persistent notice routed to fullscreen should use DEFAULT_TOAST_DURATION"
        );
    }

    #[test]
    fn set_fullscreen_notice_clears_inline_resume_and_task_preview_notices() {
        let (mut resume_app, _store) =
            test_app_with_sessions([SessionSeed::new("s-1").working_dir("/repo/ox")]);
        resume_app = resume_app.with_cwd("/repo/ox").with_session_id("s-1");
        type_text(&mut resume_app, "/resume");
        assert_eq!(resume_app.handle_key(key(KeyCode::Enter)), None);
        if let Some(state) = resume_app.resume_mut() {
            state.notice = Some(crate::app::LocalNotice::new(
                NoticeSeverity::Warn,
                "stale inline resume notice",
            ));
        } else {
            panic!("expected open resume picker");
        }

        resume_app.set_fullscreen_notice(
            NoticeSeverity::Info,
            "Mouse capture: off",
            Duration::from_secs(5),
        );

        match resume_app.resume() {
            Some(state) => assert_eq!(state.notice, None),
            None => panic!("expected open resume picker"),
        }
        assert_eq!(
            resume_app.fullscreen_notice().map(|n| n.message.as_str()),
            Some("Mouse capture: off")
        );

        let mut task_app = test_app();
        task_app.set_fullscreen(FullscreenMode::TaskPreview(TaskPreviewState {
            task_id: TaskId::Plugin {
                plugin_name: "tools".into(),
                task_id: "bg-1".into(),
            },
            scroll: ScrollState::default(),
            expand: ExpandState::default(),
            notice: Some(crate::app::LocalNotice::new(
                NoticeSeverity::Info,
                "stale inline task notice",
            )),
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

    #[test]
    fn fullscreen_inline_prompts_preserve_fullscreen_notice_until_next_key() {
        let (mut resume_app, _store) =
            test_app_with_sessions([SessionSeed::new("s-1").working_dir("/repo/ox")]);
        resume_app = resume_app.with_cwd("/repo/ox");
        type_text(&mut resume_app, "/resume");
        assert_eq!(resume_app.handle_key(key(KeyCode::Enter)), None);

        assert_inline_prompt_preserves_notice(
            &mut resume_app,
            "resume rename",
            [ctrl('r'), key('x'), key(KeyCode::Esc)],
            |app| app.resume().is_some_and(|s| s.renaming.is_some()),
        );
        assert_inline_prompt_preserves_notice(
            &mut resume_app,
            "resume delete",
            [ctrl('d'), key('x'), key('n')],
            |app| app.resume().is_some_and(|s| s.confirm_delete.is_some()),
        );
    }

    fn assert_inline_prompt_preserves_notice(
        app: &mut App,
        label: &str,
        [open_key, edit_key, close_key]: [KeyEvent; 3],
        is_prompt_open: impl Fn(&App) -> bool,
    ) {
        assert_eq!(app.handle_key(open_key), None, "{label}: open prompt");
        assert!(is_prompt_open(app), "{label}: inline prompt should open");

        let message = format!("{label} notice");
        app.notify_active_surface(
            Notice::new("tui.mouse_capture", NoticeSeverity::Info, message.clone()).queued(),
        );

        assert_eq!(app.handle_key(edit_key), None, "{label}: edit key");
        assert_eq!(
            app.fullscreen_notice().map(|n| n.message.as_str()),
            Some(message.as_str()),
            "{label}: typing into inline prompt must preserve fullscreen notice"
        );

        assert_eq!(app.handle_key(close_key), None, "{label}: close key");
        assert!(
            !is_prompt_open(app),
            "{label}: inline prompt should be closed"
        );
        assert_eq!(
            app.fullscreen_notice().map(|n| n.message.as_str()),
            Some(message.as_str()),
            "{label}: closing inline prompt must preserve fullscreen notice"
        );

        assert_eq!(
            app.handle_key(key(KeyCode::Down)),
            None,
            "{label}: next key"
        );
        assert_eq!(
            app.fullscreen_notice(),
            None,
            "{label}: next key after inline prompt closes must clear fullscreen notice"
        );
    }
}
