//! Cross-provider model and profile resolution for spawned subagents.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use ox_sys::sync::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};
use serde_json::Value;

use super::SpawnError;
use crate::catalog::{CatalogModel, ModelCatalog, ModelPricing, ResolvedModelMetadata};
use crate::client::{AuthPluginRegistry, ReasoningEffort, Wire, build_wire_with_auth};
use crate::config::{
    AgentProfile, ModelConfig, ProviderConfig, merge_extra_body, merge_server_tools,
    resolve_model_role,
};

const MAX_MATCHING_CONFIGURED_KEYS: usize = 5;
const MAX_ERROR_AVAILABLE_KEYS: usize = 8;

/// Provenance describing how a [`ResolvedModelTarget`] was selected.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum ModelResolution {
    /// Inherited the parent session's active wire and model.
    #[default]
    Inherited,
    /// Resolved a configured `[models.<key>]` alias and its provider.
    ConfiguredKey {
        /// Configured key in `[models]`.
        key: String,
        /// Configured provider alias in `[providers]`.
        provider_alias: String,
    },
    /// Treated an unrecognized model argument as a raw wire model identifier on the current
    /// session's provider wire.
    RawFallback {
        /// Raw model argument requested by the caller or profile.
        requested: String,
        /// Configured provider alias active on the current session, if known.
        session_provider_alias: Option<String>,
        /// Bounded configured `(model_key, provider_alias)` pairs matching `requested`.
        matching_configured_keys: Vec<(String, String)>,
    },
}

impl ModelResolution {
    pub(crate) fn without_resolver(model: Option<&str>) -> Self {
        model.map_or(Self::Inherited, |requested| Self::RawFallback {
            requested: requested.to_owned(),
            session_provider_alias: None,
            matching_configured_keys: Vec::new(),
        })
    }
}

/// Resolved streaming wire and model parameters for a spawned subagent.
#[derive(Clone)]
pub struct ResolvedModelTarget {
    /// Streaming wire client for the resolved provider.
    pub wire: Arc<dyn Wire>,
    /// Wire-level model identifier.
    pub model: String,
    /// Optional provider identifier reported in telemetry hooks.
    pub provider: Option<String>,
    /// Optional per-model token pricing rates.
    pub pricing: Option<ModelPricing>,
    /// Optional human-friendly display name from the model catalog.
    pub display_name: Option<String>,
    /// Optional model context window in tokens.
    pub context_window: Option<u64>,
    /// Optional maximum output tokens per turn.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort level clamped to the model catalog.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Merged provider-native server-side tools (`provider -> model`).
    pub server_tools: Vec<Value>,
    /// Merged provider-native `extra_body` parameters (`provider -> model`).
    pub extra_body: BTreeMap<String, Value>,
    /// Optional catalog model metadata used to refresh attachment resolution.
    pub catalog_model: Option<CatalogModel>,
    /// How this target was selected.
    pub resolution: ModelResolution,
}

impl ResolvedModelTarget {
    /// Returns the non-empty human-friendly model display name, falling back to [`Self::model`].
    #[must_use]
    pub fn display_model(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.model)
    }
}

/// Summary of the inherited default model and provider used when a subagent omits `model`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultModelSummary {
    /// Active `[models.<key>]` configuration key, if known.
    pub model_key: Option<String>,
    /// Wire-level model identifier.
    pub model: String,
    /// Active provider alias or wire identifier, if known.
    pub provider: Option<String>,
}

/// Resolves a subagent's optional `profile`, `model`, and `reasoning_effort` into a wire target.
pub trait ModelResolver: Send + Sync {
    /// Resolves the streaming wire client and model parameters for a subagent spawn.
    fn resolve(
        &self,
        profile: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError>;

    /// Returns configured `(model_key, provider_alias)` pairs in deterministic order.
    fn configured_model_keys(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Returns the current inherited default model and provider summary, if known.
    fn default_model_summary(&self) -> Option<DefaultModelSummary> {
        None
    }
}

struct DefaultTargetState {
    target: ResolvedModelTarget,
    model_key: Option<String>,
    provider_alias: Option<String>,
}

/// Configuration-backed [`ModelResolver`] supporting cross-provider profiles and wire caching.
pub struct ConfigModelResolver {
    parent_wire: Arc<dyn Wire>,
    parent_provider: Option<String>,
    base_target: ResolvedModelTarget,
    base_model_key: Option<String>,
    base_reasoning_effort: Option<ReasoningEffort>,
    default_target: RwLock<DefaultTargetState>,
    providers: BTreeMap<String, ProviderConfig>,
    models: BTreeMap<String, ModelConfig>,
    profiles: BTreeMap<String, AgentProfile>,
    base_model_roles: BTreeMap<String, String>,
    active_profile_model_roles: RwLock<BTreeMap<String, String>>,
    catalog: ModelCatalog,
    auth_registry: Option<AuthPluginRegistry>,
    wire_cache: Mutex<BTreeMap<String, Arc<dyn Wire>>>,
}

impl ConfigModelResolver {
    /// Creates a resolver from configuration tables and a model catalog.
    pub fn new(
        parent_wire: Arc<dyn Wire>,
        parent_provider: Option<String>,
        default_target: ResolvedModelTarget,
        providers: BTreeMap<String, ProviderConfig>,
        models: BTreeMap<String, ModelConfig>,
        profiles: BTreeMap<String, AgentProfile>,
        catalog: ModelCatalog,
    ) -> Self {
        Self {
            parent_wire,
            parent_provider: parent_provider.clone(),
            base_target: default_target.clone(),
            base_model_key: None,
            base_reasoning_effort: default_target.reasoning_effort,
            default_target: RwLock::new(DefaultTargetState {
                target: default_target,
                model_key: None,
                provider_alias: parent_provider,
            }),
            providers,
            models,
            profiles,
            base_model_roles: BTreeMap::new(),
            active_profile_model_roles: RwLock::new(BTreeMap::new()),
            catalog,
            auth_registry: None,
            wire_cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Attaches base configuration `model_roles` used to resolve `@<role>` aliases.
    #[must_use]
    pub fn with_model_roles(mut self, roles: BTreeMap<String, String>) -> Self {
        self.base_model_roles = roles;
        self
    }

    /// Attaches active top-level profile `model_roles` taking precedence over base `model_roles`.
    #[must_use]
    pub fn with_active_profile_model_roles(self, roles: BTreeMap<String, String>) -> Self {
        *write_unpoisoned(&self.active_profile_model_roles) = roles;
        self
    }

    /// Updates active top-level profile `model_roles` after a runtime `/profile` switch.
    pub fn set_active_profile_model_roles(&self, roles: BTreeMap<String, String>) {
        *write_unpoisoned(&self.active_profile_model_roles) = roles;
    }

    /// Records the base configuration default model key (or `@<role>` alias) and optional CLI
    /// reasoning effort used as fallback when switching to a profile that omits `model` or
    /// `reasoning_effort`, or when clearing the active profile (`/profile none`).
    #[must_use]
    pub fn with_base_model_fallback(
        mut self,
        base_model_key: Option<String>,
        base_reasoning_effort: Option<ReasoningEffort>,
    ) -> Self {
        self.base_model_key = base_model_key;
        self.base_reasoning_effort = base_reasoning_effort;
        self
    }
    /// Attaches an [`AuthPluginRegistry`] used when building wires for configured providers.
    #[must_use]
    pub fn with_auth_registry(mut self, registry: AuthPluginRegistry) -> Self {
        self.auth_registry = Some(registry);
        self
    }

    /// Associates the initial inherited default target with its `[models.<key>]` config key.
    #[must_use]
    pub fn with_default_model_key(self, model_key: Option<String>) -> Self {
        let mut guard = write_unpoisoned(&self.default_target);
        if let Some(alias) = model_key
            .as_deref()
            .and_then(|key| self.models.get(key))
            .map(|cfg| cfg.provider.clone())
        {
            guard.provider_alias = Some(alias);
        }
        guard.model_key = model_key;
        drop(guard);
        self
    }

    /// Updates the inherited default target used when callers omit both `profile` and `model`.
    pub fn set_default_target(&self, target: ResolvedModelTarget) {
        self.set_default_target_with_key(target, None);
    }

    /// Updates the inherited default target along with its optional `[models.<key>]` config key.
    pub fn set_default_target_with_key(
        &self,
        target: ResolvedModelTarget,
        model_key: Option<String>,
    ) {
        let mut guard = write_unpoisoned(&self.default_target);
        let provider_alias = match &target.resolution {
            ModelResolution::ConfiguredKey { provider_alias, .. } => Some(provider_alias.clone()),
            ModelResolution::RawFallback {
                session_provider_alias,
                ..
            } => session_provider_alias.clone(),
            ModelResolution::Inherited => model_key
                .as_deref()
                .and_then(|key| self.models.get(key))
                .map(|cfg| cfg.provider.clone())
                .or_else(|| {
                    Arc::ptr_eq(&target.wire, &guard.target.wire)
                        .then(|| guard.provider_alias.clone())
                        .flatten()
                })
                .or_else(|| {
                    Arc::ptr_eq(&target.wire, &self.parent_wire)
                        .then(|| self.parent_provider.clone())
                        .flatten()
                }),
        };
        *guard = DefaultTargetState {
            target,
            model_key,
            provider_alias,
        };
    }

    /// Returns the model catalog used for metadata lookup and reasoning effort clamping.
    #[must_use]
    pub const fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Resolves the [`CatalogModel`] for an optional `[models.<key>]` entry, falling back to
    /// `wire_model` when `model_key` is absent or not configured.
    #[must_use]
    pub fn catalog_model_for(
        &self,
        model_key: Option<&str>,
        wire_model: &str,
    ) -> Option<&CatalogModel> {
        model_key
            .and_then(|key| self.models.get(key))
            .and_then(|cfg| self.catalog.resolve_for_config(cfg))
            .or_else(|| self.catalog.get(wire_model))
    }

    /// Returns configured `[models.<name>]` entries in deterministic alphabetical order.
    #[must_use]
    pub const fn models(&self) -> &BTreeMap<String, ModelConfig> {
        &self.models
    }

    /// Returns configured `[providers.<name>]` entries in deterministic alphabetical order.
    #[must_use]
    pub const fn providers(&self) -> &BTreeMap<String, ProviderConfig> {
        &self.providers
    }

    /// Returns configured `[profiles.<name>]` entries in deterministic alphabetical order.
    #[must_use]
    pub const fn profiles(&self) -> &BTreeMap<String, AgentProfile> {
        &self.profiles
    }

    /// Resolves the model target and optional `[models.<key>]` for switching to `profile` (or
    /// `None` for `/profile none`), falling back to base configuration when the profile omits
    /// `model` or `reasoning_effort`.
    ///
    /// Does not mutate active profile model roles or default target on error.
    pub fn resolve_for_profile_switch(
        &self,
        profile: Option<&AgentProfile>,
    ) -> Result<(ResolvedModelTarget, Option<String>), SpawnError> {
        let empty_roles = BTreeMap::new();
        let profile_roles = profile.map_or(&empty_roles, |p| &p.model_roles);
        let layers = [profile_roles, &self.base_model_roles];

        let target = if let Some(raw_model) = profile.and_then(|p| p.model.as_deref()) {
            let resolved_model = resolve_model_role(raw_model, &layers)?;
            let effort = profile.and_then(|p| p.reasoning_effort);
            self.resolve_model_or_raw(resolved_model, effort)?
        } else if let Some(base_key) = self.base_model_key.as_deref() {
            let resolved_model = resolve_model_role(base_key, &layers)?;
            let effort = profile
                .and_then(|p| p.reasoning_effort)
                .or(self.base_reasoning_effort);
            self.resolve_model_or_raw(resolved_model, effort)?
        } else {
            let mut fallback = self.base_target.clone();
            let requested = profile
                .and_then(|p| p.reasoning_effort)
                .or(self.base_reasoning_effort);
            let metadata = self
                .catalog()
                .resolve_metadata_for_id(&fallback.model, requested);
            apply_resolved_metadata(&mut fallback, metadata);
            fallback
        };

        let active_model_key = match &target.resolution {
            ModelResolution::ConfiguredKey { key, .. } => Some(key.clone()),
            _ => None,
        };
        Ok((target, active_model_key))
    }

    /// Returns the currently active `[providers.<name>]` alias for the session, if known.
    #[must_use]
    pub fn active_provider_alias(&self) -> Option<String> {
        read_unpoisoned(&self.default_target).provider_alias.clone()
    }

    /// Returns the attached [`AuthPluginRegistry`], if any.
    #[must_use]
    pub const fn auth_registry(&self) -> Option<&AuthPluginRegistry> {
        self.auth_registry.as_ref()
    }

    /// Returns the configured default reasoning effort for a `[models.<target>]` entry (or
    /// `@<role>` alias resolving to one), if any.
    #[must_use]
    pub fn configured_reasoning_effort(&self, target: &str) -> Option<ReasoningEffort> {
        let active_roles = read_unpoisoned(&self.active_profile_model_roles);
        let resolved = resolve_model_role(target, &[&active_roles, &self.base_model_roles]).ok()?;
        self.models
            .get(resolved)
            .and_then(|model| model.reasoning_effort)
    }

    fn resolve_inherited_target(
        &self,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelTarget {
        let (mut target, model_key) = {
            let guard = read_unpoisoned(&self.default_target);
            (guard.target.clone(), guard.model_key.clone())
        };
        if target.catalog_model.is_none() {
            target.catalog_model = self
                .catalog_model_for(model_key.as_deref(), &target.model)
                .cloned();
        }
        if target.display_name.is_none() {
            target.display_name = target
                .catalog_model
                .as_ref()
                .map(|entry| entry.display_name().to_owned());
        }
        if let Some(requested) = reasoning_effort {
            target.reasoning_effort = target
                .catalog_model
                .as_ref()
                .map_or(Some(requested), |entry| {
                    entry.clamp_reasoning_effort(requested)
                });
        }
        target.resolution = ModelResolution::Inherited;
        target
    }

    fn resolve_model_or_raw(
        &self,
        target: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
        if let Some(model_cfg) = self.models.get(target) {
            self.resolve_model_config(target, model_cfg, reasoning_effort)
        } else {
            Ok(self.resolve_raw_model(target, reasoning_effort))
        }
    }

    fn resolve_model_config(
        &self,
        model_key: &str,
        model_cfg: &ModelConfig,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
        let provider_cfg =
            self.providers
                .get(&model_cfg.provider)
                .ok_or_else(|| SpawnError::UnknownProvider {
                    model: model_key.to_owned(),
                    provider: model_cfg.provider.clone(),
                    available_providers: self.providers.keys().cloned().collect(),
                })?;

        let wire = self.resolve_provider_wire(&model_cfg.provider, provider_cfg)?;
        let metadata = self
            .catalog
            .resolve_metadata_for_config(model_cfg, reasoning_effort);

        Ok(ResolvedModelTarget {
            wire,
            model: model_cfg.model.clone(),
            provider: Some(provider_cfg.wire.as_str().to_owned()),
            pricing: metadata.pricing,
            display_name: metadata.display_name,
            context_window: metadata.context_window,
            max_output_tokens: metadata.max_output_tokens,
            reasoning_effort: metadata.reasoning_effort,
            server_tools: merge_server_tools(&provider_cfg.server_tools, &model_cfg.server_tools),
            extra_body: merge_extra_body(&provider_cfg.extra_body, &model_cfg.extra_body),
            catalog_model: metadata.catalog_model,
            resolution: ModelResolution::ConfiguredKey {
                key: model_key.to_owned(),
                provider_alias: model_cfg.provider.clone(),
            },
        })
    }

    fn resolve_provider_wire(
        &self,
        provider_name: &str,
        provider_cfg: &ProviderConfig,
    ) -> Result<Arc<dyn Wire>, SpawnError> {
        if self.parent_provider.as_deref() == Some(provider_name) {
            return Ok(Arc::clone(&self.parent_wire));
        }

        if let Some(cached) = lock_unpoisoned(&self.wire_cache).get(provider_name) {
            return Ok(Arc::clone(cached));
        }

        let built = build_wire_with_auth(
            Some(provider_name.to_owned()),
            provider_cfg.clone(),
            self.auth_registry.clone(),
        )
        .map_err(|err| SpawnError::WireError(err.to_string()))?;
        let mut cache = lock_unpoisoned(&self.wire_cache);
        let entry = cache
            .entry(provider_name.to_owned())
            .or_insert_with(|| Arc::clone(&built));
        Ok(Arc::clone(entry))
    }

    fn resolve_raw_model(
        &self,
        wire_model: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelTarget {
        let metadata = self
            .catalog
            .resolve_metadata_for_id(wire_model, reasoning_effort);
        let (wire, provider, session_provider_alias) = {
            let guard = read_unpoisoned(&self.default_target);
            (
                Arc::clone(&guard.target.wire),
                guard.target.provider.clone(),
                guard.provider_alias.clone(),
            )
        };
        let matching_configured_keys: Vec<(String, String)> = self
            .models
            .iter()
            .filter(|(_, cfg)| cfg.model == wire_model)
            .take(MAX_MATCHING_CONFIGURED_KEYS)
            .map(|(key, cfg)| (key.clone(), cfg.provider.clone()))
            .collect();
        let (server_tools, extra_body) = session_provider_alias
            .as_deref()
            .and_then(|alias| self.providers.get(alias))
            .map(|cfg| (cfg.server_tools.clone(), cfg.extra_body.clone()))
            .unwrap_or_default();
        ResolvedModelTarget {
            wire,
            model: wire_model.to_owned(),
            provider,
            pricing: metadata.pricing,
            display_name: metadata.display_name,
            context_window: metadata.context_window,
            max_output_tokens: metadata.max_output_tokens,
            reasoning_effort: metadata.reasoning_effort,
            server_tools,
            extra_body,
            catalog_model: metadata.catalog_model,
            resolution: ModelResolution::RawFallback {
                requested: wire_model.to_owned(),
                session_provider_alias,
                matching_configured_keys,
            },
        }
    }
}

impl ModelResolver for ConfigModelResolver {
    fn resolve(
        &self,
        profile: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError> {
        match (profile, model) {
            (None, None) => Ok(self.resolve_inherited_target(reasoning_effort)),

            (Some(profile_name), None) => {
                let agent_profile = self
                    .profiles
                    .get(profile_name)
                    .ok_or_else(|| SpawnError::UnknownProfile(profile_name.to_owned()))?;
                let effective_effort = reasoning_effort.or(agent_profile.reasoning_effort);
                match agent_profile.model.as_deref() {
                    Some(target_key) => {
                        let active_roles = read_unpoisoned(&self.active_profile_model_roles);
                        let resolved = resolve_model_role(
                            target_key,
                            &[
                                &agent_profile.model_roles,
                                &active_roles,
                                &self.base_model_roles,
                            ],
                        )?;
                        self.resolve_model_or_raw(resolved, effective_effort)
                    }
                    None => Ok(self.resolve_inherited_target(effective_effort)),
                }
            }

            (profile_opt, Some(model_name)) => {
                let active_roles = read_unpoisoned(&self.active_profile_model_roles);
                let profile_roles = profile_opt
                    .and_then(|name| self.profiles.get(name).map(|profile| &profile.model_roles));
                let resolved = match profile_roles {
                    Some(roles) => resolve_model_role(
                        model_name,
                        &[roles, &active_roles, &self.base_model_roles],
                    )?,
                    None => {
                        resolve_model_role(model_name, &[&active_roles, &self.base_model_roles])?
                    }
                };
                self.resolve_model_or_raw(resolved, reasoning_effort)
            }
        }
    }

    fn configured_model_keys(&self) -> Vec<(String, String)> {
        self.models
            .iter()
            .map(|(key, cfg)| (key.clone(), cfg.provider.clone()))
            .collect()
    }

    fn default_model_summary(&self) -> Option<DefaultModelSummary> {
        let guard = read_unpoisoned(&self.default_target);
        Some(DefaultModelSummary {
            model_key: guard.model_key.clone(),
            model: guard.target.model.clone(),
            provider: guard
                .provider_alias
                .clone()
                .or_else(|| guard.target.provider.clone()),
        })
    }
}

fn apply_resolved_metadata(target: &mut ResolvedModelTarget, metadata: ResolvedModelMetadata) {
    target.display_name = metadata.display_name;
    target.pricing = metadata.pricing;
    target.context_window = metadata.context_window;
    target.max_output_tokens = metadata.max_output_tokens;
    target.reasoning_effort = metadata.reasoning_effort;
    target.catalog_model = metadata.catalog_model;
}

pub(crate) fn log_raw_model_fallback(
    resolution: &ModelResolution,
    provider_wire: Option<&str>,
    caller: &str,
) {
    if let ModelResolution::RawFallback {
        requested,
        session_provider_alias,
        matching_configured_keys,
    } = resolution
        && !matching_configured_keys.is_empty()
    {
        let matching_keys = matching_configured_keys
            .iter()
            .map(|(key, provider)| format!("{key} ({provider})"))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::debug!(
            caller,
            requested = %requested,
            session_provider = ?session_provider_alias,
            provider_wire = ?provider_wire,
            matching_keys = %matching_keys,
            "requested raw wire model ID matching configured model key"
        );
    }
}

pub(crate) fn raw_model_fallback_note(
    resolution: &ModelResolution,
    provider_wire: Option<&str>,
    resolver: Option<&dyn ModelResolver>,
) -> Option<String> {
    let ModelResolution::RawFallback {
        requested,
        session_provider_alias,
        matching_configured_keys,
    } = resolution
    else {
        return None;
    };

    let target_provider = match (session_provider_alias.as_deref(), provider_wire) {
        (Some(alias), Some(wire)) => format!("provider `{alias}` (wire: {wire})"),
        (Some(alias), None) => format!("provider `{alias}`"),
        (None, Some(wire)) => format!("the current session's provider (wire: {wire})"),
        (None, None) => "the current session's provider".to_owned(),
    };

    let mut sentences = vec![format!(
        "Note: `{requested}` is not a configured `[models.<key>]` alias, so it was sent as a raw wire model ID to {target_provider}."
    )];

    if !matching_configured_keys.is_empty() {
        let formatted =
            format_model_key_list(matching_configured_keys, matching_configured_keys.len());
        sentences.push(format!(
            "Configured model keys for this wire ID: {formatted}. Pass one of those keys to route to its configured provider."
        ));
    } else if let Some(resolver) = resolver {
        let available_keys = resolver.configured_model_keys();
        if !available_keys.is_empty() {
            let formatted = format_model_key_list(&available_keys, MAX_ERROR_AVAILABLE_KEYS);
            sentences.push(format!("Available configured model keys: {formatted}."));
        }
    }

    Some(sentences.join(" "))
}

fn format_model_key_list(keys: &[(String, String)], limit: usize) -> String {
    let mut parts: Vec<String> = keys
        .iter()
        .take(limit)
        .map(|(key, provider)| format!("`{key}` (provider: {provider})"))
        .collect();
    if keys.len() > limit {
        let remaining = keys.len() - limit;
        parts.push(format!("... ({remaining} more)"));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use indoc::indoc;

    use super::{
        ConfigModelResolver, DefaultModelSummary, ModelResolution, ModelResolver as _,
        ResolvedModelTarget,
    };
    use crate::catalog::{ModelCatalog, ModelPricing};
    use crate::client::{ReasoningEffort, Wire};
    use crate::config::{AgentProfile, ModelConfig, ProviderWire};
    use crate::subagent::SpawnError;
    use crate::subagent::tests::{test_model, test_target};
    use crate::test_support::{ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, test_provider_config};

    #[test]
    fn resolve_raw_model_uses_switched_default_target_wire_and_provider() {
        let initial_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let switched_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let initial_target = test_target(
            &initial_wire,
            TEST_MODEL,
            "openai",
            ModelResolution::Inherited,
        );
        let resolver = ConfigModelResolver::new(
            initial_wire,
            Some("primary".to_owned()),
            initial_target,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            ModelCatalog::builtin(),
        );

        let switched_target = test_target(
            &switched_wire,
            TEST_MODEL_ALT,
            "anthropic",
            ModelResolution::Inherited,
        );
        resolver.set_default_target_with_key(switched_target, Some("alt".to_owned()));

        let raw = resolver
            .resolve(None, Some("raw-custom-model"), None)
            .expect("raw model resolution should succeed");
        assert_eq!(raw.model, "raw-custom-model");
        assert_eq!(raw.provider.as_deref(), Some("anthropic"));
        assert!(Arc::ptr_eq(&raw.wire, &switched_wire));

        resolver.set_default_target(raw);
        assert_eq!(
            resolver.default_model_summary(),
            Some(DefaultModelSummary {
                model_key: None,
                model: "raw-custom-model".to_owned(),
                provider: Some("anthropic".to_owned()),
            })
        );
    }

    #[test]
    fn resolve_model_config_applies_inline_context_window_and_pricing_without_catalog_entry() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let pricing = ModelPricing {
            input: 0.4,
            output: 1.6,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        };
        let providers = BTreeMap::from([(
            "primary".to_owned(),
            test_provider_config(ProviderWire::OpenAi),
        )]);
        let models = BTreeMap::from([(
            "local-custom".to_owned(),
            ModelConfig {
                provider: "primary".to_owned(),
                model: "brand-new-unknown-model".to_owned(),
                extends: None,
                context_window: Some(96_000),
                max_output_tokens: Some(4_096),
                reasoning_effort: None,
                pricing: Some(pricing),
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
            },
        )]);
        let resolver = ConfigModelResolver::new(
            wire,
            Some("primary".to_owned()),
            default_target,
            providers,
            models,
            BTreeMap::new(),
            ModelCatalog::default(),
        );

        let target = resolver
            .resolve(None, Some("local-custom"), None)
            .expect("unknown model with inline overrides should resolve");
        assert_eq!(target.model, "brand-new-unknown-model");
        assert_eq!(target.context_window, Some(96_000));
        assert_eq!(target.max_output_tokens, Some(4_096));
        assert_eq!(target.pricing, Some(pricing));
    }

    #[test]
    fn resolve_model_config_keeps_shared_wire_aliases_independent() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "base-reasoning"
            name = "Base Reasoning"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium"]

            [[models]]
            id = "base-plain"
            name = "Base Plain"
            provider_wire = "openai"
            context_window = 64000
            max_output_tokens = 8192
            supports_reasoning = false
        "#})
        .unwrap();
        let pricing_a = ModelPricing {
            input: 1.0,
            output: 4.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let pricing_b = ModelPricing {
            input: 2.0,
            output: 8.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: TEST_MODEL.to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        };
        let providers = BTreeMap::from([(
            "relay".to_owned(),
            test_provider_config(ProviderWire::OpenAi),
        )]);
        let models = BTreeMap::from([
            (
                "alias-a".to_owned(),
                ModelConfig {
                    provider: "relay".to_owned(),
                    model: "shared-wire-id".to_owned(),
                    extends: Some("base-reasoning".to_owned()),
                    context_window: Some(150_000),
                    max_output_tokens: Some(4_096),
                    reasoning_effort: Some(ReasoningEffort::High),
                    pricing: Some(pricing_a),
                    server_tools: Vec::new(),
                    extra_body: BTreeMap::new(),
                },
            ),
            (
                "alias-b".to_owned(),
                ModelConfig {
                    provider: "relay".to_owned(),
                    model: "shared-wire-id".to_owned(),
                    extends: Some("base-plain".to_owned()),
                    context_window: Some(32_000),
                    max_output_tokens: Some(2_048),
                    reasoning_effort: Some(ReasoningEffort::High),
                    pricing: Some(pricing_b),
                    server_tools: Vec::new(),
                    extra_body: BTreeMap::new(),
                },
            ),
        ]);
        let resolver = ConfigModelResolver::new(
            wire,
            Some("relay".to_owned()),
            default_target,
            providers,
            models,
            BTreeMap::new(),
            catalog,
        );

        let target_a = resolver.resolve(None, Some("alias-a"), None).unwrap();
        assert_eq!(target_a.display_name.as_deref(), Some("Base Reasoning"));
        assert_eq!(target_a.context_window, Some(150_000));
        assert_eq!(target_a.max_output_tokens, Some(4_096));
        assert_eq!(target_a.pricing, Some(pricing_a));
        assert_eq!(target_a.reasoning_effort, Some(ReasoningEffort::Medium));

        let target_b = resolver.resolve(None, Some("alias-b"), None).unwrap();
        assert_eq!(target_b.display_name.as_deref(), Some("Base Plain"));
        assert_eq!(target_b.context_window, Some(32_000));
        assert_eq!(target_b.max_output_tokens, Some(2_048));
        assert_eq!(target_b.pricing, Some(pricing_b));
        assert_eq!(target_b.reasoning_effort, None);
    }

    #[test]
    fn resolve_inherited_target_clamps_effort_against_extends_base() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "bounded-base"
            provider_wire = "anthropic"
            context_window = 200000
            max_output_tokens = 32768
            supports_reasoning = true
            supported_efforts = ["low", "medium"]
        "#})
        .unwrap();
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: "corp/custom-deployment".to_owned(),
            provider: Some("anthropic".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(200_000),
            max_output_tokens: Some(32_768),
            reasoning_effort: Some(ReasoningEffort::Low),
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        };
        let models = BTreeMap::from([(
            "corp".to_owned(),
            ModelConfig {
                provider: "relay".to_owned(),
                model: "corp/custom-deployment".to_owned(),
                extends: Some("bounded-base".to_owned()),
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
            },
        )]);
        let resolver = ConfigModelResolver::new(
            wire,
            Some("relay".to_owned()),
            default_target,
            BTreeMap::new(),
            models,
            BTreeMap::new(),
            catalog,
        )
        .with_default_model_key(Some("corp".to_owned()));

        let inherited = resolver
            .resolve(None, None, Some(ReasoningEffort::Xhigh))
            .expect("inherited target should resolve");
        assert_eq!(inherited.reasoning_effort, Some(ReasoningEffort::Medium));
        assert_eq!(inherited.resolution, ModelResolution::Inherited);
    }

    #[test]
    fn resolve_inherited_target_backfills_display_name_from_catalog() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let catalog = ModelCatalog::from_toml(indoc! {r#"
            [[models]]
            id = "catalog-model"
            name = "Catalog Pretty Name"
            provider_wire = "openai"
            context_window = 128000
            max_output_tokens = 16384
        "#})
        .expect("parse catalog");
        let default_target = ResolvedModelTarget {
            wire: Arc::clone(&wire),
            model: "corp/alias-wire".to_owned(),
            provider: Some("openai".to_owned()),
            pricing: None,
            display_name: None,
            context_window: Some(128_000),
            max_output_tokens: Some(16_384),
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            catalog_model: None,
            resolution: ModelResolution::Inherited,
        };
        let models = BTreeMap::from([(
            "corp".to_owned(),
            ModelConfig {
                provider: "relay".to_owned(),
                model: "corp/alias-wire".to_owned(),
                extends: Some("catalog-model".to_owned()),
                context_window: None,
                max_output_tokens: None,
                reasoning_effort: None,
                pricing: None,
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
            },
        )]);
        let resolver = ConfigModelResolver::new(
            wire,
            Some("relay".to_owned()),
            default_target,
            BTreeMap::new(),
            models,
            BTreeMap::new(),
            catalog,
        )
        .with_default_model_key(Some("corp".to_owned()));

        let inherited = resolver
            .resolve(None, None, None)
            .expect("inherited target should resolve");
        assert_eq!(
            inherited.display_name.as_deref(),
            Some("Catalog Pretty Name")
        );
        assert_eq!(inherited.display_model(), "Catalog Pretty Name");
    }

    #[test]
    fn resolve_tracks_provenance_matching_keys_and_configured_model_keys() {
        let initial_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let providers = BTreeMap::from([
            (
                "primary".to_owned(),
                test_provider_config(ProviderWire::OpenAi),
            ),
            (
                "secondary".to_owned(),
                test_provider_config(ProviderWire::Anthropic),
            ),
        ]);
        let models = BTreeMap::from([
            ("a-match".to_owned(), test_model("secondary", "shared-wire")),
            ("b-match".to_owned(), test_model("primary", "shared-wire")),
            ("c-match".to_owned(), test_model("secondary", "shared-wire")),
            ("d-match".to_owned(), test_model("primary", "shared-wire")),
            ("e-match".to_owned(), test_model("secondary", "shared-wire")),
            ("f-match".to_owned(), test_model("primary", "shared-wire")),
            ("main".to_owned(), test_model("primary", TEST_MODEL)),
            ("alt".to_owned(), test_model("secondary", TEST_MODEL_ALT)),
        ]);
        let resolver = ConfigModelResolver::new(
            Arc::clone(&initial_wire),
            Some("primary".to_owned()),
            test_target(
                &initial_wire,
                TEST_MODEL,
                "openai",
                ModelResolution::Inherited,
            ),
            providers,
            models,
            BTreeMap::new(),
            ModelCatalog::default(),
        );

        let inherited = resolver
            .resolve(None, None, None)
            .expect("inherited resolves");
        assert_eq!(inherited.resolution, ModelResolution::Inherited);

        let configured = resolver
            .resolve(None, Some("main"), None)
            .expect("configured resolves");
        assert_eq!(
            configured.resolution,
            ModelResolution::ConfiguredKey {
                key: "main".to_owned(),
                provider_alias: "primary".to_owned(),
            }
        );

        let raw = resolver
            .resolve(None, Some("shared-wire"), None)
            .expect("raw fallback resolves");
        assert_eq!(
            raw.resolution,
            ModelResolution::RawFallback {
                requested: "shared-wire".to_owned(),
                session_provider_alias: Some("primary".to_owned()),
                matching_configured_keys: vec![
                    ("a-match".to_owned(), "secondary".to_owned()),
                    ("b-match".to_owned(), "primary".to_owned()),
                    ("c-match".to_owned(), "secondary".to_owned()),
                    ("d-match".to_owned(), "primary".to_owned()),
                    ("e-match".to_owned(), "secondary".to_owned()),
                ],
            }
        );

        assert_eq!(
            resolver.configured_model_keys(),
            vec![
                ("a-match".to_owned(), "secondary".to_owned()),
                ("alt".to_owned(), "secondary".to_owned()),
                ("b-match".to_owned(), "primary".to_owned()),
                ("c-match".to_owned(), "secondary".to_owned()),
                ("d-match".to_owned(), "primary".to_owned()),
                ("e-match".to_owned(), "secondary".to_owned()),
                ("f-match".to_owned(), "primary".to_owned()),
                ("main".to_owned(), "primary".to_owned()),
            ]
        );
    }

    #[test]
    fn set_default_target_with_key_updates_and_preserves_session_provider_alias() {
        let initial_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let switched_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let resolver = ConfigModelResolver::new(
            Arc::clone(&initial_wire),
            Some("primary".to_owned()),
            test_target(
                &initial_wire,
                TEST_MODEL,
                "openai",
                ModelResolution::Inherited,
            ),
            BTreeMap::new(),
            BTreeMap::from([("alt".to_owned(), test_model("secondary", TEST_MODEL_ALT))]),
            BTreeMap::new(),
            ModelCatalog::default(),
        );

        let switched_target = test_target(
            &switched_wire,
            TEST_MODEL_ALT,
            "anthropic",
            ModelResolution::ConfiguredKey {
                key: "alt".to_owned(),
                provider_alias: "secondary".to_owned(),
            },
        );
        resolver.set_default_target_with_key(switched_target, Some("alt".to_owned()));

        let inherited_after = resolver
            .resolve(None, None, None)
            .expect("inherited resolves");
        assert_eq!(inherited_after.resolution, ModelResolution::Inherited);

        let raw_after = resolver
            .resolve(None, Some("unlisted-wire"), None)
            .expect("raw resolves");
        assert!(Arc::ptr_eq(&raw_after.wire, &switched_wire));
        assert_eq!(
            raw_after.resolution,
            ModelResolution::RawFallback {
                requested: "unlisted-wire".to_owned(),
                session_provider_alias: Some("secondary".to_owned()),
                matching_configured_keys: Vec::new(),
            }
        );

        // Updating the default target on the same switched wire with Inherited resolution
        // preserves the current session provider alias.
        resolver.set_default_target(test_target(
            &switched_wire,
            "switched-raw-2",
            "anthropic",
            ModelResolution::Inherited,
        ));
        let raw_preserved = resolver
            .resolve(None, Some("unlisted-wire"), None)
            .expect("raw resolves after same-wire inherited update");
        assert_eq!(
            raw_preserved.resolution,
            ModelResolution::RawFallback {
                requested: "unlisted-wire".to_owned(),
                session_provider_alias: Some("secondary".to_owned()),
                matching_configured_keys: Vec::new(),
            }
        );
    }

    #[test]
    fn resolver_expands_model_roles_and_profile_switch_fallbacks() {
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
        let providers = BTreeMap::from([(
            "primary".to_owned(),
            test_provider_config(ProviderWire::OpenAi),
        )]);
        let models = BTreeMap::from([
            (
                "fast".to_owned(),
                ModelConfig {
                    reasoning_effort: Some(ReasoningEffort::Low),
                    ..test_model("primary", TEST_MODEL_ALT)
                },
            ),
            (
                "smart".to_owned(),
                ModelConfig {
                    reasoning_effort: Some(ReasoningEffort::High),
                    ..test_model("primary", TEST_MODEL)
                },
            ),
        ]);
        let profiles = BTreeMap::from([
            (
                "sub".to_owned(),
                AgentProfile {
                    model: Some("@mini".to_owned()),
                    ..AgentProfile::default()
                },
            ),
            (
                "writing".to_owned(),
                AgentProfile {
                    model: Some("@prose".to_owned()),
                    model_roles: BTreeMap::from([("prose".to_owned(), "fast".to_owned())]),
                    reasoning_effort: Some(ReasoningEffort::Medium),
                    ..AgentProfile::default()
                },
            ),
            ("plain".to_owned(), AgentProfile::default()),
            (
                "broken".to_owned(),
                AgentProfile {
                    model: Some("@missing".to_owned()),
                    ..AgentProfile::default()
                },
            ),
        ]);
        let resolver = ConfigModelResolver::new(
            Arc::clone(&wire),
            Some("primary".to_owned()),
            test_target(&wire, TEST_MODEL, "openai", ModelResolution::Inherited),
            providers,
            models,
            profiles,
            ModelCatalog::default(),
        )
        .with_model_roles(BTreeMap::from([
            ("mini".to_owned(), "fast".to_owned()),
            ("flagship".to_owned(), "smart".to_owned()),
        ]))
        .with_base_model_fallback(Some("@flagship".to_owned()), None);

        let sub_target = resolver
            .resolve(Some("sub"), None, None)
            .expect("subagent @mini resolves via base model_roles");
        assert_eq!(sub_target.model, TEST_MODEL_ALT);

        resolver.set_active_profile_model_roles(BTreeMap::from([(
            "mini".to_owned(),
            "smart".to_owned(),
        )]));
        let overridden = resolver
            .resolve(Some("sub"), None, None)
            .expect("active profile model_roles overrides base");
        assert_eq!(overridden.model, TEST_MODEL);

        let (writing_target, writing_key) = resolver
            .resolve_for_profile_switch(resolver.profiles().get("writing"))
            .expect("writing profile resolves @prose");
        assert_eq!(writing_key.as_deref(), Some("fast"));
        assert_eq!(writing_target.model, TEST_MODEL_ALT);
        assert_eq!(
            writing_target.reasoning_effort,
            Some(ReasoningEffort::Medium)
        );

        let (plain_target, plain_key) = resolver
            .resolve_for_profile_switch(resolver.profiles().get("plain"))
            .expect("plain profile falls back to base default_model");
        assert_eq!(plain_key.as_deref(), Some("smart"));
        assert_eq!(plain_target.model, TEST_MODEL);
        assert_eq!(plain_target.reasoning_effort, Some(ReasoningEffort::High));

        let (none_target, none_key) = resolver
            .resolve_for_profile_switch(None)
            .expect("none clears back to base default_model");
        assert_eq!(none_key.as_deref(), Some("smart"));
        assert_eq!(none_target.model, TEST_MODEL);

        let err = resolver
            .resolve_for_profile_switch(resolver.profiles().get("broken"))
            .err()
            .expect("unknown role must fail");
        assert!(matches!(err, SpawnError::ModelRole(_)));
    }
}
