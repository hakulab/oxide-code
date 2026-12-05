//! Contextual, rate-limited hint engine for the TUI.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use ox_core::plugin::PluginHint;
use ox_core::state::StateStore;

use crate::style::config::TuiHintsConfig;

/// Key used to persist hint display and dismissal records in [`StateStore`] `state_kv`.
pub const STATE_KV_HINTS_KEY: &str = "tui.hints";

/// Maximum character length allowed for a sanitized plugin hint.
pub const PLUGIN_HINT_MAX_CHARS: usize = 120;

/// Maximum priority allowed for a plugin hint so built-in high-priority hints stay ahead.
pub const PLUGIN_HINT_MAX_PRIORITY: i32 = 20;

/// Strips ANSI escape sequences and control characters, collapses whitespace, and caps length.
///
/// Returns `None` when no printable text remains after sanitization.
#[must_use]
pub fn sanitize_plugin_hint_text(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }

                Some(']') => {
                    _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            _ = chars.next();
                            break;
                        }
                    }
                }

                _ => {}
            }
            continue;
        }

        if matches!(ch, '\r' | '\n' | '\t') {
            cleaned.push(' ');
        } else if !ch.is_control() {
            cleaned.push(ch);
        }
    }

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }

    Some(collapsed.chars().take(PLUGIN_HINT_MAX_CHARS).collect())
}

fn prepare_plugin_hint(
    plugin_name: &str,
    hint: &PluginHint,
) -> Result<(String, String, i32), &'static str> {
    let plugin = plugin_name.trim();
    if plugin.is_empty() || plugin.chars().any(char::is_control) {
        return Err("invalid plugin name");
    }

    let id = hint.id.trim();
    if id.is_empty() || id.chars().any(char::is_control) {
        return Err("invalid hint id");
    }

    let text = sanitize_plugin_hint_text(&hint.text).ok_or("empty hint text")?;
    let namespaced_id = format!("{plugin}:{id}");
    let priority = hint.priority.clamp(0, PLUGIN_HINT_MAX_PRIORITY);
    Ok((namespaced_id, text, priority))
}

/// Condition under which a contextual hint becomes eligible to display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintTrigger {
    /// Always eligible when no higher-priority hint matches.
    Always,
    /// Eligible once the session has reached at least the given number of user turns.
    AfterTurnCount(usize),
    /// Eligible when a tool call has errored in the current transcript.
    OnToolError,
    /// Eligible when collapsed tool calls are present in the transcript.
    OnCollapsedTools,
    /// Eligible when the user has entered or pasted long input.
    OnLongInput,
    /// Eligible when emitted dynamically by a plugin.
    Plugin(String),
}

/// Static or dynamic specification for a contextual hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintSpec {
    /// Stable identifier used for rate limiting and dismissal persistence.
    pub id: String,
    /// Single-line tip text rendered in the TUI hint bar.
    pub text: String,
    /// Selection priority (higher values win).
    pub priority: i32,
    /// Condition that activates this hint.
    pub trigger: HintTrigger,
}

/// Persisted display and dismissal state for a single hint identifier.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HintRecord {
    /// Total number of times this hint has been shown.
    pub shown_count: u32,
    /// Unix epoch timestamp in milliseconds when this hint was last shown.
    pub last_shown_ms: u64,
    /// Whether the user explicitly dismissed this hint.
    pub dismissed: bool,
}

/// Snapshot of current TUI state passed to [`HintEngine::evaluate`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HintContext {
    /// Number of completed user turns in the active session.
    pub turn_count: usize,
    /// Whether the transcript contains a failed tool call.
    pub has_tool_error: bool,
    /// Whether the transcript contains collapsed tool calls.
    pub has_collapsed_tools: bool,
    /// Whether the prompt buffer contains long input or folded pastes.
    pub has_long_input: bool,
    /// Current wall-clock timestamp in Unix epoch milliseconds.
    pub now_ms: u64,
}

/// Hint currently displayed in the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveHint {
    /// Stable identifier of the active hint.
    pub id: String,
    /// Single-line tip text rendered in the TUI hint bar.
    pub text: String,
}

/// Evaluates contextual hints with per-hint caps, cooldowns, global intervals, and persistence.
#[derive(Debug, Clone)]
pub struct HintEngine {
    config: TuiHintsConfig,
    catalog: Vec<HintSpec>,
    dynamic: Vec<HintSpec>,
    records: BTreeMap<String, HintRecord>,
    active: Option<ActiveHint>,
    last_any_shown_ms: Option<u64>,
}

impl Default for HintEngine {
    fn default() -> Self {
        Self::new(TuiHintsConfig::default())
    }
}

impl HintEngine {
    /// Creates a new [`HintEngine`] populated with the built-in contextual hint catalog.
    #[must_use]
    pub fn new(config: TuiHintsConfig) -> Self {
        let mut engine = Self::with_empty_catalog(config);
        for spec in builtin_hints() {
            engine.register(spec);
        }
        engine
    }

    /// Creates a new [`HintEngine`] with an empty catalog.
    #[must_use]
    pub const fn with_empty_catalog(config: TuiHintsConfig) -> Self {
        Self {
            config,
            catalog: Vec::new(),
            dynamic: Vec::new(),
            records: BTreeMap::new(),
            active: None,
            last_any_shown_ms: None,
        }
    }

    /// Returns the active [`TuiHintsConfig`].
    #[must_use]
    pub const fn config(&self) -> TuiHintsConfig {
        self.config
    }

    /// Updates the engine configuration, clearing any active hint if hints are disabled.
    pub fn set_config(&mut self, config: TuiHintsConfig) {
        self.config = config;
        if !self.config.enabled {
            self.active = None;
        }
    }

    /// Returns the currently active contextual hint, if any.
    #[must_use]
    pub const fn active(&self) -> Option<&ActiveHint> {
        self.active.as_ref()
    }

    /// Loads persisted hint records from [`StateStore`] `state_kv`.
    pub fn load_from_store(&mut self, store: &StateStore) {
        if let Ok(Some(records)) = store.get_kv::<BTreeMap<String, HintRecord>>(STATE_KV_HINTS_KEY)
        {
            self.last_any_shown_ms = records
                .values()
                .map(|r| r.last_shown_ms)
                .filter(|&ts| ts > 0)
                .max();
            self.records = records;
        }
    }

    /// Registers a hint specification, replacing any existing catalog entry with the same `id`.
    pub fn register(&mut self, spec: HintSpec) {
        if let Some(existing) = self.catalog.iter_mut().find(|entry| entry.id == spec.id) {
            *existing = spec;
        } else {
            self.catalog.push(spec);
        }
    }

    /// Registers a sanitized plugin manifest hint under `<plugin_name>:<id>`.
    pub fn register_plugin_hint(
        &mut self,
        plugin_name: &str,
        hint: &PluginHint,
    ) -> Result<(), &'static str> {
        let (id, text, priority) = prepare_plugin_hint(plugin_name, hint)?;
        self.register(HintSpec {
            id,
            text,
            priority,
            trigger: HintTrigger::Always,
        });
        Ok(())
    }

    /// Queues a dynamic plugin-emitted hint for the next eligible evaluation.
    pub fn push_dynamic(&mut self, id: impl Into<String>, text: impl Into<String>, priority: i32) {
        let id = id.into();
        let spec = HintSpec {
            trigger: HintTrigger::Plugin(id.clone()),
            id,
            text: text.into(),
            priority,
        };
        if let Some(existing) = self.dynamic.iter_mut().find(|entry| entry.id == spec.id) {
            *existing = spec;
        } else {
            self.dynamic.push(spec);
        }
    }

    /// Validates, sanitizes, and queues a dynamic plugin hint under `<plugin_name>:<id>`.
    pub fn push_plugin_hint(
        &mut self,
        plugin_name: &str,
        hint: &PluginHint,
    ) -> Result<(), &'static str> {
        if !self.config.enabled {
            return Err("hints are disabled");
        }
        let (id, text, priority) = prepare_plugin_hint(plugin_name, hint)?;
        self.push_dynamic(id, text, priority);
        Ok(())
    }

    /// Evaluates eligible hints against `ctx`, activating and persisting the highest-priority match.
    pub fn evaluate(
        &mut self,
        ctx: &HintContext,
        store: Option<&StateStore>,
    ) -> Option<&ActiveHint> {
        if !self.config.enabled {
            self.active = None;
            return None;
        }
        if self.active.is_some() {
            return self.active.as_ref();
        }
        if !self.min_interval_elapsed(ctx.now_ms) {
            return None;
        }

        let selected = self.select_best(ctx)?;
        let active = ActiveHint {
            id: selected.id.clone(),
            text: selected.text.clone(),
        };

        let hint_id = active.id.clone();
        let record = self.records.entry(hint_id.clone()).or_default();
        record.shown_count = record.shown_count.saturating_add(1);
        record.last_shown_ms = ctx.now_ms;
        self.last_any_shown_ms = Some(ctx.now_ms);
        self.active = Some(active);

        if let Some(store) = store {
            let now_ms = ctx.now_ms;
            _ = store.update_kv::<BTreeMap<String, HintRecord>, _>(
                STATE_KV_HINTS_KEY,
                |existing| {
                    let mut map = existing.unwrap_or_default();
                    let entry = map.entry(hint_id).or_default();
                    entry.shown_count = entry.shown_count.saturating_add(1);
                    entry.last_shown_ms = now_ms;
                    map
                },
            );
        }

        self.active.as_ref()
    }

    /// Dismisses the currently active hint and persists the dismissal when `store` is provided.
    pub fn dismiss_active(&mut self, store: Option<&StateStore>) -> bool {
        let Some(active) = self.active.take() else {
            return false;
        };

        let record = self.records.entry(active.id.clone()).or_default();
        record.dismissed = true;

        if let Some(store) = store {
            let id = active.id;
            _ = store.update_kv::<BTreeMap<String, HintRecord>, _>(
                STATE_KV_HINTS_KEY,
                |existing| {
                    let mut map = existing.unwrap_or_default();
                    map.entry(id).or_default().dismissed = true;
                    map
                },
            );
        }

        true
    }

    fn min_interval_elapsed(&self, now_ms: u64) -> bool {
        let Some(last) = self.last_any_shown_ms else {
            return true;
        };
        let min_interval_ms = self.config.min_interval_secs.saturating_mul(1000);
        now_ms.saturating_sub(last) >= min_interval_ms
    }

    fn is_eligible(&self, spec: &HintSpec, ctx: &HintContext) -> bool {
        if !matches_trigger(&spec.trigger, ctx) {
            return false;
        }
        let Some(record) = self.records.get(&spec.id) else {
            return self.config.max_shows_per_hint > 0;
        };
        if record.dismissed || record.shown_count >= self.config.max_shows_per_hint {
            return false;
        }
        if record.last_shown_ms == 0 {
            return true;
        }
        let cooldown_ms = self.config.cooldown_secs.saturating_mul(1000);
        ctx.now_ms.saturating_sub(record.last_shown_ms) >= cooldown_ms
    }

    fn select_best(&mut self, ctx: &HintContext) -> Option<HintSpec> {
        let best_dynamic = self
            .dynamic
            .iter()
            .enumerate()
            .filter(|(_, spec)| self.is_eligible(spec, ctx))
            .max_by_key(|(_, spec)| spec.priority)
            .map(|(idx, spec)| (idx, spec.priority));

        let best_catalog = self
            .catalog
            .iter()
            .enumerate()
            .filter(|(_, spec)| self.is_eligible(spec, ctx))
            .max_by_key(|(_, spec)| spec.priority)
            .map(|(idx, spec)| (idx, spec.priority));

        match (best_dynamic, best_catalog) {
            (Some((dyn_idx, dyn_priority)), Some((_, cat_priority)))
                if dyn_priority >= cat_priority =>
            {
                Some(self.dynamic.remove(dyn_idx))
            }
            (Some((dyn_idx, _)), None) => Some(self.dynamic.remove(dyn_idx)),
            (_, Some((cat_idx, _))) => Some(self.catalog[cat_idx].clone()),
            (None, None) => None,
        }
    }
}

const fn matches_trigger(trigger: &HintTrigger, ctx: &HintContext) -> bool {
    match trigger {
        HintTrigger::Always | HintTrigger::Plugin(_) => true,
        HintTrigger::AfterTurnCount(min_turns) => ctx.turn_count >= *min_turns,
        HintTrigger::OnToolError => ctx.has_tool_error,
        HintTrigger::OnCollapsedTools => ctx.has_collapsed_tools,
        HintTrigger::OnLongInput => ctx.has_long_input,
    }
}

fn builtin_hints() -> Vec<HintSpec> {
    vec![
        HintSpec {
            id: "builtin.collapsed_tools".to_owned(),
            text: "Press Ctrl+O to expand or collapse tool output".to_owned(),
            priority: 30,
            trigger: HintTrigger::OnCollapsedTools,
        },
        HintSpec {
            id: "builtin.tool_error".to_owned(),
            text: "Use /rewind to roll back to an earlier turn".to_owned(),
            priority: 25,
            trigger: HintTrigger::OnToolError,
        },
        HintSpec {
            id: "builtin.long_input".to_owned(),
            text: "Long pastes fold into chips automatically, or press Ctrl+G for $EDITOR"
                .to_owned(),
            priority: 20,
            trigger: HintTrigger::OnLongInput,
        },
        HintSpec {
            id: "builtin.stats".to_owned(),
            text: "Run /stats to inspect session token usage and cost".to_owned(),
            priority: 10,
            trigger: HintTrigger::AfterTurnCount(3),
        },
        HintSpec {
            id: "builtin.shell_prefix".to_owned(),
            text: "Prefix a prompt with ! to run a local shell command".to_owned(),
            priority: 5,
            trigger: HintTrigger::AfterTurnCount(1),
        },
    ]
}

#[cfg(test)]
mod tests {
    use ox_core::state::StateStore;

    use super::*;

    fn test_config() -> TuiHintsConfig {
        TuiHintsConfig {
            enabled: true,
            max_shows_per_hint: 2,
            cooldown_secs: 60,
            min_interval_secs: 10,
        }
    }

    #[test]
    fn disabled_config_suppresses_all_hints() {
        let mut cfg = test_config();
        cfg.enabled = false;
        let mut engine = HintEngine::new(cfg);
        let ctx = HintContext {
            turn_count: 5,
            has_tool_error: true,
            has_collapsed_tools: true,
            has_long_input: true,
            now_ms: 100_000,
        };
        assert!(engine.evaluate(&ctx, None).is_none());
    }

    #[test]
    fn priority_order_and_min_interval_are_enforced() {
        let mut engine = HintEngine::with_empty_catalog(test_config());
        engine.register(HintSpec {
            id: "low".to_owned(),
            text: "Low priority".to_owned(),
            priority: 1,
            trigger: HintTrigger::Always,
        });
        engine.register(HintSpec {
            id: "high".to_owned(),
            text: "High priority".to_owned(),
            priority: 10,
            trigger: HintTrigger::Always,
        });

        let first = engine
            .evaluate(
                &HintContext {
                    now_ms: 10_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("high-priority hint should activate");
        assert_eq!(first.id, "high");

        assert!(engine.dismiss_active(None));
        assert!(engine.active().is_none());

        // Within min_interval_secs (10s = 10_000ms), no new hint should activate.
        assert!(
            engine
                .evaluate(
                    &HintContext {
                        now_ms: 15_000,
                        ..HintContext::default()
                    },
                    None,
                )
                .is_none()
        );

        // Once min_interval_secs elapses, the next eligible hint activates.
        let second = engine
            .evaluate(
                &HintContext {
                    now_ms: 20_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("low-priority hint should activate after min_interval");
        assert_eq!(second.id, "low");
    }

    #[test]
    fn cooldown_max_shows_and_persistence_round_trip() {
        let store = StateStore::open_in_memory().expect("in-memory state store");
        let cfg = TuiHintsConfig {
            enabled: true,
            max_shows_per_hint: 2,
            cooldown_secs: 60,
            min_interval_secs: 0,
        };

        let mut engine = HintEngine::with_empty_catalog(cfg);
        engine.register(HintSpec {
            id: "tip.one".to_owned(),
            text: "Tip one".to_owned(),
            priority: 5,
            trigger: HintTrigger::Always,
        });

        let shown = engine
            .evaluate(
                &HintContext {
                    now_ms: 100_000,
                    ..HintContext::default()
                },
                Some(&store),
            )
            .expect("first show should succeed");
        assert_eq!(shown.id, "tip.one");

        // Reload in a fresh engine to verify persistence and cooldown.
        let mut reloaded = HintEngine::with_empty_catalog(cfg);
        reloaded.register(HintSpec {
            id: "tip.one".to_owned(),
            text: "Tip one".to_owned(),
            priority: 5,
            trigger: HintTrigger::Always,
        });
        reloaded.load_from_store(&store);

        // Still inside 60s cooldown (130_000 - 100_000 = 30_000 < 60_000).
        assert!(
            reloaded
                .evaluate(
                    &HintContext {
                        now_ms: 130_000,
                        ..HintContext::default()
                    },
                    Some(&store),
                )
                .is_none()
        );

        // Past cooldown: second show succeeds.
        let second = reloaded
            .evaluate(
                &HintContext {
                    now_ms: 160_000,
                    ..HintContext::default()
                },
                Some(&store),
            )
            .expect("second show should succeed after cooldown");
        assert_eq!(second.id, "tip.one");

        // Dismiss and verify persisted dismissal prevents future shows even if cap were higher.
        assert!(reloaded.dismiss_active(Some(&store)));
        let records: BTreeMap<String, HintRecord> = store
            .get_kv(STATE_KV_HINTS_KEY)
            .expect("read state_kv")
            .expect("hints map should exist");
        let rec = records.get("tip.one").expect("tip.one record");
        assert_eq!(rec.shown_count, 2);
        assert!(rec.dismissed);
    }

    #[test]
    fn dynamic_plugin_hint_takes_priority_and_respects_caps() {
        let mut engine = HintEngine::new(test_config());
        engine.push_dynamic("plugin.git", "Run /diff to review staged changes", 100);

        let active = engine
            .evaluate(
                &HintContext {
                    turn_count: 5,
                    has_collapsed_tools: true,
                    now_ms: 50_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("plugin hint should win on priority");
        assert_eq!(active.id, "plugin.git");
        assert_eq!(active.text, "Run /diff to review staged changes");
    }

    #[test]
    fn zero_max_shows_clock_skew_and_disable_config_edge_cases() {
        // max_shows_per_hint = 0 suppresses all hints.
        let mut zero_cfg = test_config();
        zero_cfg.max_shows_per_hint = 0;
        let mut zero_engine = HintEngine::with_empty_catalog(zero_cfg);
        zero_engine.register(HintSpec {
            id: "zero".to_owned(),
            text: "Never shown".to_owned(),
            priority: 1,
            trigger: HintTrigger::Always,
        });
        assert!(
            zero_engine
                .evaluate(
                    &HintContext {
                        now_ms: 100_000,
                        ..HintContext::default()
                    },
                    None,
                )
                .is_none()
        );

        // Clock skew (now_ms < last_shown_ms) saturates to 0 elapsed and respects intervals.
        let mut skew_engine = HintEngine::with_empty_catalog(test_config());
        skew_engine.register(HintSpec {
            id: "a".to_owned(),
            text: "Tip A".to_owned(),
            priority: 2,
            trigger: HintTrigger::Always,
        });
        skew_engine.register(HintSpec {
            id: "b".to_owned(),
            text: "Tip B".to_owned(),
            priority: 1,
            trigger: HintTrigger::Always,
        });
        assert!(
            skew_engine
                .evaluate(
                    &HintContext {
                        now_ms: 50_000,
                        ..HintContext::default()
                    },
                    None,
                )
                .is_some()
        );
        assert!(skew_engine.dismiss_active(None));
        assert!(
            skew_engine
                .evaluate(
                    &HintContext {
                        now_ms: 10_000,
                        ..HintContext::default()
                    },
                    None,
                )
                .is_none()
        );

        // set_config with enabled = false clears an already active hint.
        let mut toggle_engine = HintEngine::with_empty_catalog(test_config());
        toggle_engine.register(HintSpec {
            id: "active".to_owned(),
            text: "Active tip".to_owned(),
            priority: 1,
            trigger: HintTrigger::Always,
        });
        assert!(
            toggle_engine
                .evaluate(
                    &HintContext {
                        now_ms: 10_000,
                        ..HintContext::default()
                    },
                    None,
                )
                .is_some()
        );
        let mut disabled = test_config();
        disabled.enabled = false;
        toggle_engine.set_config(disabled);
        assert!(toggle_engine.active().is_none());
    }

    #[test]
    fn sanitize_plugin_hint_text_strips_ansi_control_whitespace_and_truncates() {
        // CSI, OSC (BEL and ST), bare ESC, newlines, tabs, and other control chars.
        let raw = "\x1b[31mRun\x1b[0m \x1b]0;window title\x07/diff\t\n\x1b]8;;https://example.com\x1b\\now\x00\x08  \x1b please";
        assert_eq!(
            sanitize_plugin_hint_text(raw).as_deref(),
            Some("Run /diff now please")
        );

        // Only escape sequences and whitespace yields None.
        assert_eq!(sanitize_plugin_hint_text(" \x1b[32m\t\n\x00 "), None);

        // Truncated to PLUGIN_HINT_MAX_CHARS characters.
        let long = "a".repeat(PLUGIN_HINT_MAX_CHARS + 25);
        let sanitized = sanitize_plugin_hint_text(&long).expect("non-empty");
        assert_eq!(sanitized.chars().count(), PLUGIN_HINT_MAX_CHARS);
    }

    #[test]
    fn plugin_hint_guardrails_validate_namespace_and_clamp_priority() {
        let mut engine = HintEngine::new(test_config());

        // Rejects empty/whitespace/control plugin names and IDs.
        let valid_hint = PluginHint {
            id: "tip".to_owned(),
            text: "Use /git-diff".to_owned(),
            priority: 100,
        };
        assert!(engine.register_plugin_hint("   ", &valid_hint).is_err());
        assert!(
            engine
                .register_plugin_hint("bad\nname", &valid_hint)
                .is_err()
        );
        assert!(
            engine
                .register_plugin_hint(
                    "git",
                    &PluginHint {
                        id: "  ".to_owned(),
                        text: "Use /git-diff".to_owned(),
                        priority: 10,
                    },
                )
                .is_err()
        );
        assert!(
            engine
                .push_plugin_hint(
                    "git",
                    &PluginHint {
                        id: "bad\x1bid".to_owned(),
                        text: "Use /git-diff".to_owned(),
                        priority: 10,
                    },
                )
                .is_err()
        );
        assert!(
            engine
                .push_plugin_hint(
                    "git",
                    &PluginHint {
                        id: "empty".to_owned(),
                        text: "\x1b[31m   \n\t".to_owned(),
                        priority: 10,
                    },
                )
                .is_err()
        );

        // Priority is clamped to PLUGIN_HINT_MAX_PRIORITY (20), below builtin.collapsed_tools (30).
        engine
            .push_plugin_hint(
                "git",
                &PluginHint {
                    id: "diff".to_owned(),
                    text: "\x1b[1mRun /diff\x1b[0m\nsoon".to_owned(),
                    priority: 999,
                },
            )
            .expect("valid plugin hint");

        let builtin = engine
            .evaluate(
                &HintContext {
                    has_collapsed_tools: true,
                    now_ms: 10_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("builtin collapsed_tools should beat clamped plugin hint");
        assert_eq!(builtin.id, "builtin.collapsed_tools");

        // Dismiss builtin and wait for min_interval so the namespaced, sanitized plugin hint activates.
        assert!(engine.dismiss_active(None));
        let plugin = engine
            .evaluate(
                &HintContext {
                    has_collapsed_tools: true,
                    now_ms: 25_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("plugin hint should activate next");
        assert_eq!(plugin.id, "git:diff");
        assert_eq!(plugin.text, "Run /diff soon");
    }

    fn make_plugin_hint(id: &str, text: &str, priority: i32) -> PluginHint {
        PluginHint {
            id: id.to_owned(),
            text: text.to_owned(),
            priority,
        }
    }

    #[test]
    fn plugin_hint_respects_enabled_max_shows_cooldown_and_single_slot() {
        let mut disabled = test_config();
        disabled.enabled = false;
        let mut disabled_engine = HintEngine::with_empty_catalog(disabled);
        assert!(
            disabled_engine
                .push_plugin_hint("git", &make_plugin_hint("diff", "Run /diff", 10))
                .is_err()
        );

        let cfg = TuiHintsConfig {
            enabled: true,
            max_shows_per_hint: 1,
            cooldown_secs: 60,
            min_interval_secs: 10,
        };
        let mut engine = HintEngine::with_empty_catalog(cfg);
        engine
            .register_plugin_hint("git", &make_plugin_hint("first", "First tip", 5))
            .expect("register first");
        let first = engine
            .evaluate(
                &HintContext {
                    now_ms: 10_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("first activates");
        assert_eq!(first.id, "git:first");

        // Single-slot throttling: pushing a higher-priority dynamic hint does not preempt active.
        engine
            .push_plugin_hint("git", &make_plugin_hint("second", "Second tip", 20))
            .expect("push second");
        let still_first = engine
            .evaluate(
                &HintContext {
                    now_ms: 15_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("active hint stays in single slot");
        assert_eq!(still_first.id, "git:first");

        // Dismiss first. Within min_interval (10s), second cannot activate yet.
        assert!(engine.dismiss_active(None));
        assert!(
            engine
                .evaluate(
                    &HintContext {
                        now_ms: 15_000,
                        ..HintContext::default()
                    },
                    None
                )
                .is_none()
        );

        // After min_interval, second activates.
        let second = engine
            .evaluate(
                &HintContext {
                    now_ms: 20_000,
                    ..HintContext::default()
                },
                None,
            )
            .expect("second activates after min_interval");
        assert_eq!(second.id, "git:second");

        // After dismissal, max_shows_per_hint (1) prevents second from showing again.
        assert!(engine.dismiss_active(None));
        engine
            .push_plugin_hint("git", &make_plugin_hint("second", "Second tip again", 20))
            .expect("re-push second");
        assert!(
            engine
                .evaluate(
                    &HintContext {
                        now_ms: 100_000,
                        ..HintContext::default()
                    },
                    None
                )
                .is_none()
        );
    }
}
