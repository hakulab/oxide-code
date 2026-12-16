//! Keyed notice store with sequential toast queue playback for the TUI notice bar.

use std::time::{Duration, Instant};

/// Default display duration for sequentially queued toast notices.
pub const DEFAULT_TOAST_DURATION: Duration = Duration::from_secs(5);

/// Visual severity and display priority for a [`Notice`].
///
/// Ordered from lowest to highest priority (`Error > Warn > Info`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoticeSeverity {
    /// Informational or transient feedback notice.
    Info,
    /// Non-fatal warning or degraded service notice.
    Warn,
    /// Failure or unavailable resource notice.
    Error,
}

/// Action performed when the user clicks a [`Notice`] in the TUI notice bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NoticeAction {
    /// Dismiss the currently displayed notice immediately, advancing to the next queued notice.
    #[default]
    Dismiss,
    /// Open the `/plugin` status overlay.
    OpenPluginStatus,
}

impl NoticeAction {
    /// Default concise action hint rendered beside notices using this action.
    #[must_use]
    pub const fn default_hint(self) -> &'static str {
        match self {
            Self::Dismiss => "click to dismiss",
            Self::OpenPluginStatus => "click or /plugin",
        }
    }
}

/// Expiration policy for a [`Notice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLifetime {
    /// Plays sequentially in the toast queue for `duration` once active, then disappears.
    ///
    /// Intended for non-preemptive notices. Preemptive (`urgent` or `spinner`) notices should use
    /// [`Self::Transient`] or [`Self::Persistent`].
    Queued {
        /// Display duration once this notice reaches the front of the toast queue.
        duration: Duration,
    },
    /// Automatically pruned once `expires_at` is reached, regardless of display order.
    Transient {
        /// Monotonic timestamp at which this notice expires.
        expires_at: Instant,
    },
    /// Remains active until explicitly removed or replaced.
    Persistent,
}

/// A single keyed status or warning pill displayed in the TUI notice bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// Stable deduplication key (for example `"quit.pending"` or `"plugin.unavailable"`).
    pub key: String,
    /// Display priority and styling severity.
    pub severity: NoticeSeverity,
    /// Primary single-line status message.
    pub message: String,
    /// Whether to render an animated spinner prefix instead of a static severity glyph.
    pub spinner: bool,
    /// Whether this notice takes display priority over non-urgent notices regardless of severity
    /// (for example interactive double-press quit confirmation).
    pub urgent: bool,
    /// Click behavior when the user selects this notice in the notice bar.
    pub action: NoticeAction,
    /// Optional secondary hint rendered after the message (for example `"click or /plugin"`).
    pub action_hint: Option<String>,
    /// Expiration policy for this notice.
    pub lifetime: NoticeLifetime,
}

impl Notice {
    /// Creates a persistent, non-spinning notice with default dismiss action and no action hint.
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
        }
    }

    /// Sets whether this notice displays an animated spinner indicator.
    #[must_use]
    pub const fn with_spinner(mut self, spinner: bool) -> Self {
        self.spinner = spinner;
        self
    }

    /// Marks this notice as urgent so it surfaces ahead of non-urgent notices regardless of
    /// severity.
    #[must_use]
    pub const fn with_urgent(mut self, urgent: bool) -> Self {
        self.urgent = urgent;
        self
    }

    /// Sets the click action performed when the user clicks this notice in the notice bar.
    #[must_use]
    pub const fn with_action(mut self, action: NoticeAction) -> Self {
        self.action = action;
        self
    }

    /// Attaches a secondary action hint rendered after the primary message.
    #[must_use]
    pub fn with_action_hint(mut self, hint: impl Into<String>) -> Self {
        self.action_hint = Some(hint.into());
        self
    }

    /// Attaches the default concise action hint for the notice's configured [`NoticeAction`].
    #[must_use]
    pub fn with_default_action_hint(mut self) -> Self {
        self.action_hint = Some(self.action.default_hint().to_owned());
        self
    }

    /// Marks this notice as a sequentially queued toast with [`DEFAULT_TOAST_DURATION`].
    #[must_use]
    pub const fn queued(self) -> Self {
        self.queued_for(DEFAULT_TOAST_DURATION)
    }

    /// Marks this notice as a sequentially queued toast visible for `duration` once active.
    ///
    /// Intended for non-preemptive notices. Preemptive (`urgent` or `spinner`) notices are treated
    /// as fixed-deadline transient notices starting at insertion time.
    #[must_use]
    pub const fn queued_for(mut self, duration: Duration) -> Self {
        self.lifetime = NoticeLifetime::Queued { duration };
        self
    }

    /// Marks this notice as transient, expiring at `expires_at`.
    #[must_use]
    pub const fn transient_until(mut self, expires_at: Instant) -> Self {
        self.lifetime = NoticeLifetime::Transient { expires_at };
        self
    }

    /// Marks this notice as transient, expiring after `ttl` from `now`.
    #[must_use]
    pub fn transient_for(mut self, now: Instant, ttl: Duration) -> Self {
        self.lifetime = NoticeLifetime::Transient {
            expires_at: now + ttl,
        };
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

/// Keyed store of active urgent, spinning, and sequentially queued notices for the TUI notice bar.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NoticeCenter {
    entries: Vec<Notice>,
    active_toast: Option<ActiveToast>,
}

impl NoticeCenter {
    /// Creates an empty [`NoticeCenter`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            active_toast: None,
        }
    }

    /// Inserts or replaces the notice with `notice.key`.
    ///
    /// Preemptive (urgent or spinning) notices refresh recency order. Queued notices update in
    /// place when already present, refreshing the active toast's timer if it is currently playing.
    pub fn upsert(&mut self, notice: Notice) {
        self.upsert_at(notice, Instant::now());
    }

    /// Inserts or replaces `notice` using an explicit monotonic timestamp `now`.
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

    /// Removes the notice matching `key`, returning `true` when one was present.
    pub fn remove(&mut self, key: &str) -> bool {
        self.remove_at(key, Instant::now())
    }

    /// Removes the notice matching `key` at `now`, returning `true` when one was present.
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

    /// Removes all notices whose key starts with `prefix`, returning the number removed.
    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        self.remove_prefix_at(prefix, Instant::now())
    }

    /// Removes all notices whose key starts with `prefix` at `now`, returning the number removed.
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

    /// Dismisses the currently displayed [`Self::primary`] notice immediately, advancing to the
    /// next queued notice if any.
    pub fn dismiss_primary(&mut self) -> Option<Notice> {
        self.dismiss_primary_at(Instant::now())
    }

    /// Dismisses the currently displayed [`Self::primary`] notice at `now`.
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

    /// Returns the active notice matching `key`, if any.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Notice> {
        self.entries.iter().find(|existing| existing.key == key)
    }

    /// Removes expired transient notices and advances the active queued toast when its display
    /// window elapses, returning `true` if any notice was pruned.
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

    /// Returns the earliest expiration timestamp among active notices, if any.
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

    /// Returns `true` when at least one active notice requests a spinner animation.
    #[must_use]
    pub fn has_spinner(&self) -> bool {
        self.entries.iter().any(|notice| notice.spinner)
    }

    /// Returns `true` when no notices are active.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of active notices (currently displayed plus queued).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns the currently displayed notice.
    ///
    /// Priority order: urgent notices (highest severity, most recent) > in-flight spinner notices
    /// (highest severity, most recent) > active queued toast (FIFO).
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

    /// Iterates over all active notices in queue / insertion order (oldest to newest).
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Notice, NoticeAction, NoticeCenter, NoticeSeverity};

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
}
