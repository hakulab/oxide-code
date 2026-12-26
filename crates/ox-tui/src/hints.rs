//! Contextual, rate-limited hint engine for the TUI.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ox_core::plugin::PluginHint;
use ox_sys::{fs as ox_fs, xdg};
use serde::{Deserialize, Serialize};

use crate::input::keymap::{CommandId, Keymap};
use crate::style::config::{TuiHintsConfig, TuiTriggerConfig};

pub const TUI_HINTS_FILENAME: &str = "tui-hints.json";

pub const HINT_ID_COLLAPSED_TOOLS: &str = "builtin.collapsed_tools";
pub const HINT_ID_TOOL_ERROR: &str = "builtin.tool_error";
pub const HINT_ID_LONG_INPUT: &str = "builtin.long_input";
pub const HINT_ID_CLEAR_INPUT: &str = "builtin.clear_input";
pub const HINT_ID_SHELL_PREFIX: &str = "builtin.shell_prefix";

#[must_use]
pub fn default_hint_store_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join(TUI_HINTS_FILENAME))
}

#[derive(Debug, Default)]
pub struct HintStore {
    path: Option<PathBuf>,
    in_memory: BTreeMap<String, HintRecord>,
}

impl HintStore {
    #[must_use]
    pub fn open_default() -> Option<Self> {
        default_hint_store_path().map(Self::open)
    }

    /// Creates the file lazily on first write.
    #[must_use]
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            in_memory: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn in_memory() -> Self {
        Self {
            path: None,
            in_memory: BTreeMap::new(),
        }
    }

    /// Returns an empty map when the file is absent or unreadable.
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

pub const PLUGIN_HINT_MAX_CHARS: usize = 120;

/// Caps plugin hint priority so built-in high-priority hints stay ahead.
pub const PLUGIN_HINT_MAX_PRIORITY: i32 = 20;

/// Strips ANSI escape sequences and control characters, collapses whitespace, and caps length to
/// `PLUGIN_HINT_MAX_CHARS`. Returns `None` if no printable text remains.
#[must_use]
pub fn sanitize_plugin_hint_text(raw: &str) -> Option<String> {
    crate::sanitize_single_line_text(raw)
        .map(|text| text.chars().take(PLUGIN_HINT_MAX_CHARS).collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintTrigger {
    Always,
    AfterTurnCount(usize),
    OnToolError,
    OnCollapsedTools,
    OnLongInput,
    Plugin,
}

impl HintTrigger {
    #[must_use]
    pub const fn is_contextual(self) -> bool {
        matches!(
            self,
            Self::OnToolError | Self::OnCollapsedTools | Self::OnLongInput | Self::Plugin
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintSpec {
    pub id: String,
    pub text: String,
    /// Higher values win.
    pub priority: i32,
    pub trigger: HintTrigger,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HintRecord {
    pub shown_count: u32,
    /// Unix epoch milliseconds.
    pub last_shown_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dismissed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub demonstrated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HintContext {
    pub turn_count: usize,
    pub has_tool_error: bool,
    pub has_collapsed_tools: bool,
    pub has_long_input: bool,
    /// Unix epoch milliseconds.
    pub now_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveHint {
    pub id: String,
    pub text: String,
}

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
    /// Populated with the built-in hint catalog.
    #[must_use]
    pub fn new(config: TuiHintsConfig) -> Self {
        Self::with_triggers(config, TuiTriggerConfig::default())
    }

    /// Populated with the built-in hint catalog using configured trigger prefixes.
    #[must_use]
    pub fn with_triggers(config: TuiHintsConfig, triggers: TuiTriggerConfig) -> Self {
        Self::with_triggers_and_keymap(config, triggers, &Keymap::default())
    }

    /// Populated with the built-in hint catalog using configured trigger prefixes and keymap.
    #[must_use]
    pub fn with_triggers_and_keymap(
        config: TuiHintsConfig,
        triggers: TuiTriggerConfig,
        keymap: &Keymap,
    ) -> Self {
        let mut engine = Self::with_empty_catalog(config);
        for spec in builtin_hints(triggers, keymap) {
            engine.register(spec);
        }
        engine
    }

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

    #[must_use]
    pub const fn config(&self) -> TuiHintsConfig {
        self.config
    }

    /// Clears any active hint if `config.enabled` is `false`.
    pub fn set_config(&mut self, config: TuiHintsConfig) {
        self.config = config;
        if !self.config.enabled {
            self.active = None;
        }
    }

    /// Updates built-in hint wording to match the configured trigger prefixes.
    pub fn set_triggers(&mut self, triggers: TuiTriggerConfig) {
        self.set_triggers_and_keymap(triggers, &Keymap::default());
    }

    /// Updates built-in hint wording to match the configured trigger prefixes and keymap.
    pub fn set_triggers_and_keymap(&mut self, triggers: TuiTriggerConfig, keymap: &Keymap) {
        for updated in builtin_hints(triggers, keymap) {
            if let Some(existing) = self.catalog.iter_mut().find(|spec| spec.id == updated.id) {
                existing.text.clone_from(&updated.text);
            }
            if let Some(active) = self.active.as_mut()
                && active.id == updated.id
            {
                active.text = updated.text;
            }
        }
    }

    #[must_use]
    pub const fn active(&self) -> Option<&ActiveHint> {
        self.active.as_ref()
    }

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

    /// Replaces any existing catalog entry with the same `id`.
    pub fn register(&mut self, spec: HintSpec) {
        if let Some(existing) = self.catalog.iter_mut().find(|entry| entry.id == spec.id) {
            *existing = spec;
        } else {
            self.catalog.push(spec);
        }
    }

    /// Namespaces the hint under `<plugin_name>:<id>` and clamps priority to
    /// [`PLUGIN_HINT_MAX_PRIORITY`].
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

    /// Namespaces the hint under `<plugin_name>:<id>` and errors if hints are disabled or invalid.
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
        Some(self.activate_hint(selected.id, selected.text, ctx.now_ms, store))
    }

    pub fn try_activate_contextual(
        &mut self,
        id: &str,
        text: impl Into<String>,
        now_ms: u64,
        store: Option<&mut HintStore>,
    ) -> Option<&ActiveHint> {
        if !self.config.enabled {
            self.active = None;
            return None;
        }
        if self.active.is_some()
            || !self.min_interval_elapsed(now_ms)
            || !self.is_record_eligible(id, self.config.max_shows_per_hint, now_ms)
        {
            return None;
        }
        Some(self.activate_hint(id.to_owned(), text.into(), now_ms, store))
    }

    fn activate_hint(
        &mut self,
        id: String,
        text: String,
        now_ms: u64,
        store: Option<&mut HintStore>,
    ) -> &ActiveHint {
        let record = self.records.entry(id.clone()).or_default();
        record.shown_count = record.shown_count.saturating_add(1);
        record.last_shown_ms = now_ms;
        self.last_any_shown_ms = Some(now_ms);

        if let Some(store) = store {
            let hint_id = id.clone();
            store.update(|map| {
                let entry = map.entry(hint_id).or_default();
                entry.shown_count = entry.shown_count.saturating_add(1);
                entry.last_shown_ms = now_ms;
            });
        }

        self.active.insert(ActiveHint { id, text })
    }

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

    pub fn mark_demonstrated(&mut self, hint_id: &str, store: Option<&mut HintStore>) -> bool {
        let already_demonstrated = self
            .records
            .get(hint_id)
            .is_some_and(|record| record.demonstrated);
        let matches_active = self
            .active
            .as_ref()
            .is_some_and(|active| active.id == hint_id);
        if already_demonstrated && !matches_active {
            return false;
        }

        if matches_active {
            self.active = None;
        }

        let record = self.records.entry(hint_id.to_owned()).or_default();
        let changed = !record.demonstrated;
        record.demonstrated = true;

        if changed && let Some(store) = store {
            let id = hint_id.to_owned();
            store.update(|map| {
                map.entry(id).or_default().demonstrated = true;
            });
        }

        changed || matches_active
    }

    fn min_interval_elapsed(&self, now_ms: u64) -> bool {
        let Some(last) = self.last_any_shown_ms else {
            return true;
        };
        let min_interval_ms = self.config.min_interval_secs.saturating_mul(1000);
        now_ms.saturating_sub(last) >= min_interval_ms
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

    fn best_eligible_index(&self, specs: &[HintSpec], ctx: &HintContext) -> Option<(usize, i32)> {
        specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| self.is_eligible(spec, ctx))
            .max_by_key(|(_, spec)| (spec.priority, spec.trigger.is_contextual()))
            .map(|(idx, spec)| (idx, spec.priority))
    }

    fn is_eligible(&self, spec: &HintSpec, ctx: &HintContext) -> bool {
        if !matches_trigger(&spec.trigger, ctx) {
            return false;
        }
        let max_shows = if spec.trigger.is_contextual() {
            self.config.max_shows_per_hint
        } else {
            self.config.max_shows_per_hint.min(1)
        };
        self.is_record_eligible(&spec.id, max_shows, ctx.now_ms)
    }

    fn is_record_eligible(&self, hint_id: &str, max_shows: u32, now_ms: u64) -> bool {
        if max_shows == 0 {
            return false;
        }
        let Some(record) = self.records.get(hint_id) else {
            return true;
        };
        if record.dismissed || record.demonstrated || record.shown_count >= max_shows {
            return false;
        }
        if record.last_shown_ms == 0 {
            return true;
        }
        let cooldown_ms = self.config.cooldown_secs.saturating_mul(1000);
        now_ms.saturating_sub(record.last_shown_ms) >= cooldown_ms
    }
}

fn builtin_hints(triggers: TuiTriggerConfig, keymap: &Keymap) -> Vec<HintSpec> {
    let command_prefix = triggers.command;
    let shell_prefix = triggers.shell;
    let expand_key = keymap
        .compact_label(CommandId::ToggleExpand)
        .unwrap_or_else(|| "Ctrl+O".to_owned());
    let editor_key = keymap
        .compact_label(CommandId::OpenEditor)
        .unwrap_or_else(|| "Ctrl+G".to_owned());
    vec![
        HintSpec {
            id: HINT_ID_COLLAPSED_TOOLS.to_owned(),
            text: format!("Press {expand_key} to expand or collapse tool output"),
            priority: 30,
            trigger: HintTrigger::OnCollapsedTools,
        },
        HintSpec {
            id: HINT_ID_TOOL_ERROR.to_owned(),
            text: format!("Use {command_prefix}rewind to roll back to an earlier turn"),
            priority: 25,
            trigger: HintTrigger::OnToolError,
        },
        HintSpec {
            id: HINT_ID_LONG_INPUT.to_owned(),
            text: format!(
                "Long pastes fold into inline tokens automatically, or press {editor_key} for $EDITOR"
            ),
            priority: 20,
            trigger: HintTrigger::OnLongInput,
        },
        HintSpec {
            id: HINT_ID_SHELL_PREFIX.to_owned(),
            text: format!("Prefix a prompt with {shell_prefix} to run a local shell command"),
            priority: 5,
            trigger: HintTrigger::AfterTurnCount(1),
        },
    ]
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

const fn matches_trigger(trigger: &HintTrigger, ctx: &HintContext) -> bool {
    match trigger {
        HintTrigger::Always | HintTrigger::Plugin => true,
        HintTrigger::AfterTurnCount(min_turns) => ctx.turn_count >= *min_turns,
        HintTrigger::OnToolError => ctx.has_tool_error,
        HintTrigger::OnCollapsedTools => ctx.has_collapsed_tools,
        HintTrigger::OnLongInput => ctx.has_long_input,
    }
}

#[cfg(test)]
mod tests;
