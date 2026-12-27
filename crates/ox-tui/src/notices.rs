//! Keyed notice store with sequential toast queue playback for the TUI notice bar.

use std::time::{Duration, Instant};

pub(crate) const DEFAULT_TOAST_DURATION: Duration = Duration::from_secs(5);

/// Ordered from lowest to highest priority (`Error > Danger > Warn > Accent > Info`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoticeSeverity {
    Info,
    Accent,
    Warn,
    Danger,
    Error,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NoticeAction {
    #[default]
    Dismiss,
    OpenPluginStatus,
}

impl NoticeAction {
    #[must_use]
    pub const fn default_hint(self) -> &'static str {
        match self {
            Self::Dismiss => "click to dismiss",
            Self::OpenPluginStatus => "click or /plugin",
        }
    }

    #[must_use]
    pub fn default_hint_for_prefix(self, command_prefix: char) -> String {
        match self {
            Self::Dismiss => "click to dismiss".to_owned(),
            Self::OpenPluginStatus => format!("click or {command_prefix}plugin"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLifetime {
    /// Plays sequentially for `duration` once at the front of the queue. Preemptive (`urgent` or
    /// `spinner`) notices are normalized to [`Self::Transient`] on insertion.
    Queued {
        duration: Duration,
    },
    Transient {
        expires_at: Instant,
    },
    Persistent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Deduplication key.
    pub key: String,
    pub severity: NoticeSeverity,
    pub message: String,
    pub spinner: bool,
    /// Preempts non-urgent notices regardless of severity.
    pub urgent: bool,
    pub action: NoticeAction,
    pub action_hint: Option<String>,
    pub lifetime: NoticeLifetime,
    pub started_at: Option<Instant>,
}

impl Notice {
    /// Defaults to persistent, non-urgent, non-spinning, and [`NoticeAction::Dismiss`].
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        severity: NoticeSeverity,
        message: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            severity,
            message: message.into(),
            spinner: false,
            urgent: false,
            action: NoticeAction::Dismiss,
            action_hint: None,
            lifetime: NoticeLifetime::Persistent,
            started_at: None,
        }
    }

    #[must_use]
    pub const fn with_spinner(mut self, spinner: bool) -> Self {
        self.spinner = spinner;
        self
    }

    #[must_use]
    pub const fn with_urgent(mut self, urgent: bool) -> Self {
        self.urgent = urgent;
        self
    }

    #[must_use]
    pub const fn with_action(mut self, action: NoticeAction) -> Self {
        self.action = action;
        self
    }

    #[must_use]
    pub fn with_action_hint(mut self, hint: impl Into<String>) -> Self {
        self.action_hint = Some(hint.into());
        self
    }

    #[must_use]
    pub fn with_default_action_hint(mut self) -> Self {
        self.action_hint = Some(self.action.default_hint().to_owned());
        self
    }

    #[must_use]
    pub fn with_default_action_hint_for_prefix(mut self, command_prefix: char) -> Self {
        self.action_hint = Some(self.action.default_hint_for_prefix(command_prefix));
        self
    }

    #[must_use]
    pub const fn queued(self) -> Self {
        self.queued_for(DEFAULT_TOAST_DURATION)
    }

    #[must_use]
    pub const fn queued_for(mut self, duration: Duration) -> Self {
        self.lifetime = NoticeLifetime::Queued { duration };
        self
    }

    #[must_use]
    pub const fn transient_until(mut self, expires_at: Instant) -> Self {
        self.lifetime = NoticeLifetime::Transient { expires_at };
        self
    }

    #[must_use]
    pub fn transient_for(mut self, now: Instant, ttl: Duration) -> Self {
        self.lifetime = NoticeLifetime::Transient {
            expires_at: now + ttl,
        };
        self
    }

    #[must_use]
    pub const fn with_started_at(mut self, started_at: Option<Instant>) -> Self {
        self.started_at = started_at;
        self
    }

    const fn is_preemptive(&self) -> bool {
        self.urgent || self.spinner
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveToast {
    key: String,
    expires_at: Instant,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoticeCenter {
    entries: Vec<Notice>,
    active_toast: Option<ActiveToast>,
}

impl NoticeCenter {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            active_toast: None,
        }
    }

    /// Preemptive notices refresh recency order. Queued notices update in place and reset the
    /// active toast timer if playing.
    pub fn upsert(&mut self, notice: Notice) {
        self.upsert_at(notice, Instant::now());
    }

    pub fn upsert_at(&mut self, mut notice: Notice, now: Instant) {
        if notice.is_preemptive() {
            if let NoticeLifetime::Queued { duration } = notice.lifetime {
                notice.lifetime = NoticeLifetime::Transient {
                    expires_at: now + duration,
                };
            }
            if self
                .active_toast
                .as_ref()
                .is_some_and(|toast| toast.key == notice.key)
            {
                self.active_toast = None;
            }
            self.entries.retain(|existing| existing.key != notice.key);
            self.entries.push(notice);
        } else if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|existing| existing.key == notice.key)
        {
            let refresh_active = self
                .active_toast
                .as_ref()
                .is_some_and(|toast| toast.key == notice.key);
            *existing = notice;
            if refresh_active {
                self.active_toast = None;
            }
        } else {
            self.entries.push(notice);
        }
        self.sync_active_toast(now);
    }

    pub fn remove(&mut self, key: &str) -> bool {
        self.remove_at(key, Instant::now())
    }

    pub fn remove_at(&mut self, key: &str, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries.retain(|existing| existing.key != key);
        if self.entries.len() == before {
            return false;
        }
        if self
            .active_toast
            .as_ref()
            .is_some_and(|toast| toast.key == key)
        {
            self.active_toast = None;
        }
        self.sync_active_toast(now);
        true
    }

    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        self.remove_prefix_at(prefix, Instant::now())
    }

    pub fn remove_prefix_at(&mut self, prefix: &str, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|existing| !existing.key.starts_with(prefix));
        let removed = before - self.entries.len();
        if removed > 0 {
            if self
                .active_toast
                .as_ref()
                .is_some_and(|toast| toast.key.starts_with(prefix))
            {
                self.active_toast = None;
            }
            self.sync_active_toast(now);
        }
        removed
    }

    pub fn dismiss_primary_at(&mut self, now: Instant) -> Option<Notice> {
        let key = self.primary()?.key.clone();
        let idx = self.entries.iter().position(|entry| entry.key == key)?;
        let removed = self.entries.remove(idx);
        if self
            .active_toast
            .as_ref()
            .is_some_and(|toast| toast.key == key)
        {
            self.active_toast = None;
        }
        self.sync_active_toast(now);
        Some(removed)
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Notice> {
        self.entries.iter().find(|existing| existing.key == key)
    }

    pub fn prune_expired(&mut self, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries.retain(|notice| match notice.lifetime {
            NoticeLifetime::Queued { .. } | NoticeLifetime::Persistent => true,
            NoticeLifetime::Transient { expires_at } => now < expires_at,
        });
        if let Some(toast) = &self.active_toast
            && now >= toast.expires_at
        {
            let expired_key = toast.key.clone();
            self.entries.retain(|notice| notice.key != expired_key);
            self.active_toast = None;
        }
        let changed = self.entries.len() != before;
        self.sync_active_toast(now);
        changed
    }

    #[must_use]
    pub fn next_expiry(&self) -> Option<Instant> {
        let transient_min = self
            .entries
            .iter()
            .filter_map(|notice| match notice.lifetime {
                NoticeLifetime::Transient { expires_at } => Some(expires_at),
                NoticeLifetime::Queued { .. } | NoticeLifetime::Persistent => None,
            })
            .min();
        let active_toast_expiry = self.active_toast.as_ref().map(|toast| toast.expires_at);
        match (transient_min, active_toast_expiry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    #[must_use]
    pub fn next_elapsed_tick(&self, now: Instant) -> Option<Instant> {
        let started_at = self.primary()?.started_at?;
        let next_sec = now
            .saturating_duration_since(started_at)
            .as_secs()
            .saturating_add(1);
        Some(started_at + Duration::from_secs(next_sec))
    }

    #[must_use]
    pub fn has_spinner(&self) -> bool {
        self.entries.iter().any(|notice| notice.spinner)
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Priority order: urgent (highest severity, most recent) > spinner (highest severity, most
    /// recent) > active queued toast (FIFO).
    #[must_use]
    pub fn primary(&self) -> Option<&Notice> {
        if let Some(urgent) = self
            .entries
            .iter()
            .filter(|notice| notice.urgent)
            .max_by_key(|notice| notice.severity)
        {
            return Some(urgent);
        }
        if let Some(spinner) = self
            .entries
            .iter()
            .filter(|notice| notice.spinner)
            .max_by_key(|notice| notice.severity)
        {
            return Some(spinner);
        }
        if let Some(active) = &self.active_toast
            && let Some(entry) = self
                .entries
                .iter()
                .find(|notice| !notice.is_preemptive() && notice.key == active.key)
        {
            return Some(entry);
        }
        self.entries.iter().find(|notice| !notice.is_preemptive())
    }

    /// Insertion order (oldest to newest).
    pub fn iter(&self) -> impl Iterator<Item = &Notice> {
        self.entries.iter()
    }

    fn sync_active_toast(&mut self, now: Instant) {
        if self.entries.iter().any(Notice::is_preemptive) {
            self.active_toast = None;
            return;
        }
        if let Some(active) = &self.active_toast
            && self.entries.iter().any(|notice| {
                !notice.is_preemptive()
                    && notice.key == active.key
                    && matches!(notice.lifetime, NoticeLifetime::Queued { .. })
            })
        {
            return;
        }
        self.active_toast = self
            .entries
            .iter()
            .find(|notice| !notice.is_preemptive())
            .and_then(|notice| match notice.lifetime {
                NoticeLifetime::Queued { duration } => Some(ActiveToast {
                    key: notice.key.clone(),
                    expires_at: now + duration,
                }),
                NoticeLifetime::Transient { .. } | NoticeLifetime::Persistent => None,
            });
    }
}

/// Converts a Unix epoch millisecond timestamp into a monotonic [`Instant`] anchored at
/// `(wall_now_ms, mono_now)`, clamping future timestamps to `mono_now` and avoiding underflow on
/// short-uptime hosts.
#[must_use]
pub fn epoch_ms_to_instant(started_at_ms: i64, wall_now_ms: i64, mono_now: Instant) -> Instant {
    let elapsed_ms = u64::try_from(wall_now_ms.saturating_sub(started_at_ms).max(0)).unwrap_or(0);
    mono_now
        .checked_sub(Duration::from_millis(elapsed_ms))
        .unwrap_or(mono_now)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Notice, NoticeAction, NoticeCenter, NoticeSeverity, epoch_ms_to_instant};

    #[test]
    fn primary_orders_urgent_then_spinner_then_fifo_queue() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();
        assert!(center.is_empty());
        assert_eq!(center.primary(), None);

        center.upsert_at(
            Notice::new("toast.one", NoticeSeverity::Info, "first toast")
                .queued_for(Duration::from_secs(5)),
            base,
        );
        center.upsert_at(
            Notice::new("toast.two", NoticeSeverity::Error, "second toast")
                .queued_for(Duration::from_secs(5)),
            base + Duration::from_secs(1),
        );
        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("toast.one"),
            "active queued toast should finish its turn before later queued notices"
        );

        center.upsert_at(
            Notice::new("spin.load", NoticeSeverity::Info, "loading").with_spinner(true),
            base + Duration::from_secs(2),
        );
        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("spin.load"),
            "in-flight spinner notice must preempt queued toasts"
        );

        center.upsert_at(
            Notice::new("urgent.quit", NoticeSeverity::Warn, "confirm").with_urgent(true),
            base + Duration::from_secs(3),
        );
        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("urgent.quit"),
            "urgent notice must preempt active spinners and queued toasts"
        );
    }

    #[test]
    fn queued_toasts_play_sequentially_and_disappear_cleanly() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();

        center.upsert_at(
            Notice::new("one", NoticeSeverity::Error, "first").queued_for(Duration::from_secs(5)),
            base,
        );
        center.upsert_at(
            Notice::new("two", NoticeSeverity::Warn, "second").queued_for(Duration::from_secs(4)),
            base,
        );
        center.upsert_at(
            Notice::new("three", NoticeSeverity::Info, "third").queued_for(Duration::from_secs(3)),
            base,
        );

        assert_eq!(center.len(), 3);
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("one"));
        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(5)));

        assert!(!center.prune_expired(base + Duration::from_secs(4)));
        assert_eq!(center.len(), 3);

        assert!(center.prune_expired(base + Duration::from_secs(5)));
        assert_eq!(center.len(), 2);
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("two"));
        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(9)));

        assert!(center.prune_expired(base + Duration::from_secs(9)));
        assert_eq!(center.len(), 1);
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("three"));
        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(12)));

        assert!(center.prune_expired(base + Duration::from_secs(12)));
        assert!(center.is_empty());
        assert_eq!(center.primary(), None);
        assert_eq!(center.next_expiry(), None);
    }

    #[test]
    fn preemption_pauses_toast_queue_and_gives_full_window_when_cleared() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();

        center.upsert_at(
            Notice::new("toast.a", NoticeSeverity::Error, "plugin failed")
                .queued_for(Duration::from_secs(5)),
            base,
        );
        center.upsert_at(
            Notice::new("quit.pending", NoticeSeverity::Warn, "press again")
                .with_urgent(true)
                .transient_for(base + Duration::from_secs(1), Duration::from_secs(2)),
            base + Duration::from_secs(1),
        );

        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("quit.pending")
        );
        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(3)));

        assert!(center.prune_expired(base + Duration::from_secs(3)));
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("toast.a"));
        assert_eq!(
            center.next_expiry(),
            Some(base + Duration::from_secs(8)),
            "queued toast should receive its full display window once preemption ends"
        );
    }

    #[test]
    fn upsert_deduplicates_by_key_and_dismiss_advances_queue() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();

        center.upsert_at(
            Notice::new("plugin.a", NoticeSeverity::Warn, "degraded")
                .with_action(NoticeAction::OpenPluginStatus)
                .with_default_action_hint()
                .queued_for(Duration::from_secs(5)),
            base,
        );
        center.upsert_at(
            Notice::new("plugin.b", NoticeSeverity::Warn, "slow")
                .queued_for(Duration::from_secs(4)),
            base + Duration::from_secs(1),
        );
        assert_eq!(center.len(), 2);

        center.upsert_at(
            Notice::new("plugin.a", NoticeSeverity::Warn, "still degraded")
                .queued_for(Duration::from_secs(5)),
            base + Duration::from_secs(2),
        );
        assert_eq!(center.len(), 2);
        assert_eq!(
            center
                .primary()
                .map(|n| (n.key.as_str(), n.message.as_str())),
            Some(("plugin.a", "still degraded")),
            "re-upserting active toast should update it in place"
        );
        assert_eq!(
            center.next_expiry(),
            Some(base + Duration::from_secs(7)),
            "re-upserting active toast should refresh its display deadline"
        );

        let dismissed = center.dismiss_primary_at(base + Duration::from_secs(3));
        assert_eq!(dismissed.map(|n| n.key), Some("plugin.a".to_owned()));
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("plugin.b"));
        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(7)));

        assert_eq!(
            center.remove_prefix_at("plugin.", base + Duration::from_secs(4)),
            1
        );
        assert!(center.is_empty());
        assert_eq!(center.next_expiry(), None);
    }

    #[test]
    fn has_spinner_tracks_active_spinning_notices() {
        let mut center = NoticeCenter::new();
        assert!(!center.has_spinner());

        center.upsert(Notice::new("idle", NoticeSeverity::Info, "static"));
        assert!(!center.has_spinner());

        center.upsert(
            Notice::new("restarting", NoticeSeverity::Warn, "restarting").with_spinner(true),
        );
        assert!(center.has_spinner());

        center.upsert(Notice::new("restarting", NoticeSeverity::Warn, "done"));
        assert!(!center.has_spinner());
    }

    #[test]
    fn preemptive_queued_notices_normalize_to_fixed_deadline_transient() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();

        center.upsert_at(
            Notice::new("urgent.queued", NoticeSeverity::Warn, "urgent")
                .with_urgent(true)
                .queued_for(Duration::from_secs(2)),
            base,
        );
        center.upsert_at(
            Notice::new("spinner.queued", NoticeSeverity::Info, "spinning")
                .with_spinner(true)
                .queued_for(Duration::from_secs(4)),
            base,
        );

        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(2)));
        assert!(center.prune_expired(base + Duration::from_secs(2)));
        assert_eq!(center.get("urgent.queued"), None);
        assert_eq!(center.next_expiry(), Some(base + Duration::from_secs(4)));

        assert!(center.prune_expired(base + Duration::from_secs(4)));
        assert!(center.is_empty());
        assert_eq!(center.next_expiry(), None);
    }

    #[test]
    fn notice_severity_orders_accent_and_danger() {
        assert!(NoticeSeverity::Info < NoticeSeverity::Accent);
        assert!(NoticeSeverity::Accent < NoticeSeverity::Warn);
        assert!(NoticeSeverity::Warn < NoticeSeverity::Danger);
        assert!(NoticeSeverity::Danger < NoticeSeverity::Error);

        let base = Instant::now();
        let mut center = NoticeCenter::new();
        center.upsert_at(
            Notice::new("info", NoticeSeverity::Info, "info").with_urgent(true),
            base,
        );
        center.upsert_at(
            Notice::new("accent", NoticeSeverity::Accent, "accent").with_urgent(true),
            base,
        );
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("accent"));

        center.upsert_at(
            Notice::new("warn", NoticeSeverity::Warn, "warn").with_urgent(true),
            base,
        );
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("warn"));

        center.upsert_at(
            Notice::new("danger", NoticeSeverity::Danger, "danger").with_urgent(true),
            base,
        );
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("danger"));

        center.upsert_at(
            Notice::new("error", NoticeSeverity::Error, "error").with_urgent(true),
            base,
        );
        assert_eq!(center.primary().map(|n| n.key.as_str()), Some("error"));
    }

    #[test]
    fn next_elapsed_tick_tracks_primary_started_at() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();
        assert_eq!(center.next_elapsed_tick(base), None);

        center.upsert_at(Notice::new("plain", NoticeSeverity::Info, "plain"), base);
        assert_eq!(center.next_elapsed_tick(base), None);

        center.upsert_at(
            Notice::new("timed", NoticeSeverity::Accent, "goal running")
                .with_urgent(true)
                .with_started_at(Some(base)),
            base,
        );
        assert_eq!(
            center.next_elapsed_tick(base),
            Some(base + Duration::from_secs(1))
        );
        assert_eq!(
            center.next_elapsed_tick(base + Duration::from_millis(999)),
            Some(base + Duration::from_secs(1))
        );
        assert_eq!(
            center.next_elapsed_tick(base + Duration::from_secs(1)),
            Some(base + Duration::from_secs(2))
        );
        assert_eq!(
            center.next_elapsed_tick(base + Duration::from_millis(2450)),
            Some(base + Duration::from_secs(3))
        );
    }

    #[test]
    fn epoch_ms_to_instant_handles_past_future_and_underflow() {
        let mono_now = Instant::now();
        let wall_now_ms = 1_700_000_000_000_i64;

        let past = epoch_ms_to_instant(wall_now_ms - 5_000, wall_now_ms, mono_now);
        assert_eq!(
            mono_now.saturating_duration_since(past),
            Duration::from_secs(5)
        );

        let future = epoch_ms_to_instant(wall_now_ms + 30_000, wall_now_ms, mono_now);
        assert_eq!(future, mono_now);

        let ancient = epoch_ms_to_instant(i64::MIN, wall_now_ms, mono_now);
        let expected_ancient = mono_now
            .checked_sub(Duration::from_millis(
                u64::try_from(i64::MAX).expect("i64::MAX fits in u64"),
            ))
            .unwrap_or(mono_now);
        assert_eq!(ancient, expected_ancient);
    }

    #[test]
    fn remove_prefix_clears_matching_entries_only() {
        let base = Instant::now();
        let mut center = NoticeCenter::new();
        center.upsert_at(
            Notice::new("plugin.notice.goal.loop", NoticeSeverity::Accent, "a"),
            base,
        );
        center.upsert_at(
            Notice::new("plugin.notice.goal.gate", NoticeSeverity::Info, "b"),
            base,
        );
        center.upsert_at(
            Notice::new("plugin.notice.other.x", NoticeSeverity::Info, "c"),
            base,
        );

        assert_eq!(center.remove_prefix("plugin.notice.goal."), 2);
        assert_eq!(center.len(), 1);
        assert_eq!(
            center.primary().map(|n| n.key.as_str()),
            Some("plugin.notice.other.x")
        );
        assert_eq!(center.remove_prefix("plugin.notice.goal."), 0);
    }
}
