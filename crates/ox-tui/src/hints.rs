//! Contextual, rate-limited hint engine for the TUI.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ox_core::plugin::PluginHint;
use ox_sys::{fs as ox_fs, xdg};
use serde::{Deserialize, Serialize};

use crate::style::config::TuiHintsConfig;

/// Filename used to persist TUI hint display and dismissal records under `$XDG_STATE_HOME/ox/`.
pub const TUI_HINTS_FILENAME: &str = "tui-hints.json";

/// Returns the default TUI hints persistence path (`$XDG_STATE_HOME/ox/tui-hints.json`).
#[must_use]
pub fn default_hint_store_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join(TUI_HINTS_FILENAME))
}

/// JSON-backed store for persisted TUI hint display and dismissal records.
#[derive(Debug, Default)]
pub struct HintStore {
    path: Option<PathBuf>,
    in_memory: BTreeMap<String, HintRecord>,
}

impl HintStore {
    /// Opens a file-backed [`HintStore`] at `$XDG_STATE_HOME/ox/tui-hints.json`.
    #[must_use]
    pub fn open_default() -> Option<Self> {
        default_hint_store_path().map(Self::open)
    }

    /// Opens a file-backed [`HintStore`] at `path`, creating the file lazily on first write.
    #[must_use]
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            in_memory: BTreeMap::new(),
        }
    }

    /// Creates an ephemeral in-memory [`HintStore`] for tests and non-persisted runs.
    #[must_use]
    pub const fn in_memory() -> Self {
        Self {
            path: None,
            in_memory: BTreeMap::new(),
        }
    }

    /// Loads persisted hint records, returning an empty map when the file is absent or unreadable.
    #[must_use]
    pub fn load(&self) -> BTreeMap<String, HintRecord> {
        let Some(path) = &self.path else {
            return self.in_memory.clone();
        };
        ox_fs::read_optional(path)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Updates persisted hint records by applying `update` to the current map and saving the
    /// result.
    pub fn update<F>(&mut self, update: F)
    where
        F: FnOnce(&mut BTreeMap<String, HintRecord>),
    {
        let mut map = self.load();
        update(&mut map);
        if let Some(path) = &self.path {
            if let Ok(bytes) = serde_json::to_vec_pretty(&map) {
                _ = ox_fs::atomic_write_private(path, &bytes);
            }
        } else {
            self.in_memory = map;
        }
    }
}

/// Maximum character length allowed for a sanitized plugin hint.
pub const PLUGIN_HINT_MAX_CHARS: usize = 120;

/// Maximum priority allowed for a plugin hint so built-in high-priority hints stay ahead.
pub const PLUGIN_HINT_MAX_PRIORITY: i32 = 20;

/// Strips ANSI CSI / OSC escape sequences and control characters and collapses whitespace into a
/// single line.
///
/// Returns `None` when no printable text remains after sanitization.
#[must_use]
pub(crate) fn sanitize_single_line_text(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut pending_space = false;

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

        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else if !ch.is_control() {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }

    (!out.is_empty()).then_some(out)
}

/// Strips ANSI escape sequences and control characters, collapses whitespace, and caps length.
///
/// Returns `None` when no printable text remains after sanitization.
#[must_use]
pub fn sanitize_plugin_hint_text(raw: &str) -> Option<String> {
    sanitize_single_line_text(raw).map(|text| text.chars().take(PLUGIN_HINT_MAX_CHARS).collect())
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    Plugin,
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

    /// Loads persisted hint records from `store`.
    pub fn load_from_store(&mut self, store: &HintStore) {
        let records = store.load();
        if !records.is_empty() {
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
        let spec = HintSpec {
            id: id.into(),
            text: text.into(),
            priority,
            trigger: HintTrigger::Plugin,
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

    /// Evaluates eligible hints against `ctx`, activating and persisting the top-priority match.
    pub fn evaluate(
        &mut self,
        ctx: &HintContext,
        store: Option<&mut HintStore>,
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
        let record = self.records.entry(selected.id.clone()).or_default();
        record.shown_count = record.shown_count.saturating_add(1);
        record.last_shown_ms = ctx.now_ms;
        self.last_any_shown_ms = Some(ctx.now_ms);

        if let Some(store) = store {
            let hint_id = selected.id.clone();
            let now_ms = ctx.now_ms;
            store.update(|map| {
                let entry = map.entry(hint_id).or_default();
                entry.shown_count = entry.shown_count.saturating_add(1);
                entry.last_shown_ms = now_ms;
            });
        }

        self.active = Some(ActiveHint {
            id: selected.id,
            text: selected.text,
        });
        self.active.as_ref()
    }

    /// Dismisses the currently active hint and persists the dismissal when `store` is provided.
    pub fn dismiss_active(&mut self, store: Option<&mut HintStore>) -> bool {
        let Some(active) = self.active.take() else {
            return false;
        };

        let record = self.records.entry(active.id.clone()).or_default();
        record.dismissed = true;

        if let Some(store) = store {
            let id = active.id;
            store.update(|map| {
                map.entry(id).or_default().dismissed = true;
            });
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

    fn best_eligible_index(&self, specs: &[HintSpec], ctx: &HintContext) -> Option<(usize, i32)> {
        specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| self.is_eligible(spec, ctx))
            .max_by_key(|(_, spec)| spec.priority)
            .map(|(idx, spec)| (idx, spec.priority))
    }

    fn select_best(&mut self, ctx: &HintContext) -> Option<HintSpec> {
        let best_dynamic = self.best_eligible_index(&self.dynamic, ctx);
        let best_catalog = self.best_eligible_index(&self.catalog, ctx);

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
        HintTrigger::Always | HintTrigger::Plugin => true,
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
            id: "builtin.shell_prefix".to_owned(),
            text: "Prefix a prompt with ! to run a local shell command".to_owned(),
            priority: 5,
            trigger: HintTrigger::AfterTurnCount(1),
        },
    ]
}

#[cfg(test)]
mod tests;
