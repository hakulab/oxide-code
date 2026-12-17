//! Cross-provider model and profile resolution for spawned subagents.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use super::SpawnError;
use crate::catalog::{ModelCatalog, ModelPricing};
use crate::client::{ReasoningEffort, Wire, build_wire};
use crate::config::{AgentProfile, ModelConfig, ProviderConfig};
use crate::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};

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

/// Resolves a subagent's optional `profile`, `model`, and `reasoning_effort` into a wire target.
pub trait ModelResolver: Send + Sync {
    /// Resolves the streaming wire client and model parameters for a subagent spawn.
    fn resolve(
        &self,
        profile: Option<&str>,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<ResolvedModelTarget, SpawnError>;
}

/// Configuration-backed [`ModelResolver`] supporting cross-provider profiles and wire caching.
pub struct ConfigModelResolver {
    parent_wire: Arc<dyn Wire>,
    parent_provider: Option<String>,
    default_target: RwLock<ResolvedModelTarget>,
    providers: BTreeMap<String, ProviderConfig>,
    models: BTreeMap<String, ModelConfig>,
    profiles: BTreeMap<String, AgentProfile>,
    catalog: ModelCatalog,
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
            parent_provider,
            default_target: RwLock::new(default_target),
            providers,
            models,
            profiles,
            catalog,
            wire_cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// Updates the inherited default target used when callers omit both `profile` and `model`.
    pub fn set_default_target(&self, target: ResolvedModelTarget) {
        *write_unpoisoned(&self.default_target) = target;
    }

    /// Returns the model catalog used for metadata lookup and reasoning effort clamping.
    #[must_use]
    pub const fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// Returns configured `[models.<name>]` entries in deterministic alphabetical order.
    #[must_use]
    pub const fn models(&self) -> &BTreeMap<String, ModelConfig> {
        &self.models
    }

    /// Returns the configured default reasoning effort for a `[models.<target>]` entry, if any.
    #[must_use]
    pub fn configured_reasoning_effort(&self, target: &str) -> Option<ReasoningEffort> {
        self.models
            .get(target)
            .and_then(|model| model.reasoning_effort)
    }

    fn resolve_inherited_target(
        &self,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> ResolvedModelTarget {
        let mut target = read_unpoisoned(&self.default_target).clone();
        if reasoning_effort.is_some() {
            target.reasoning_effort = self
                .catalog
                .clamp_reasoning_effort(&target.model, reasoning_effort);
        }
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
                })?;

        let wire = self.resolve_provider_wire(&model_cfg.provider, provider_cfg)?;
        let catalog_entry = self.catalog.get(&model_cfg.model);
        let display_name = catalog_entry.map(|entry| entry.display_name().to_owned());
        let context_window = catalog_entry.map(|entry| u64::from(entry.context_window));
        let max_output_tokens = model_cfg
            .max_output_tokens
            .or_else(|| catalog_entry.map(|entry| entry.max_output_tokens));
        let reasoning_effort = self.catalog.clamp_reasoning_effort(
            &model_cfg.model,
            reasoning_effort.or(model_cfg.reasoning_effort),
        );

        Ok(ResolvedModelTarget {
            wire,
            model: model_cfg.model.clone(),
            provider: Some(provider_cfg.wire.as_str().to_owned()),
            pricing: catalog_entry.and_then(|entry| entry.pricing),
            display_name,
            context_window,
            max_output_tokens,
            reasoning_effort,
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

        let built = build_wire(provider_cfg.clone())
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
        let catalog_entry = self.catalog.get(wire_model);
        let default_provider = read_unpoisoned(&self.default_target).provider.clone();
        ResolvedModelTarget {
            wire: Arc::clone(&self.parent_wire),
            model: wire_model.to_owned(),
            provider: default_provider,
            pricing: catalog_entry.and_then(|entry| entry.pricing),
            display_name: catalog_entry.map(|entry| entry.display_name().to_owned()),
            context_window: catalog_entry.map(|entry| u64::from(entry.context_window)),
            max_output_tokens: catalog_entry.map(|entry| entry.max_output_tokens),
            reasoning_effort: self
                .catalog
                .clamp_reasoning_effort(wire_model, reasoning_effort),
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
                    Some(target_key) => self.resolve_model_or_raw(target_key, effective_effort),
                    None => Ok(self.resolve_inherited_target(effective_effort)),
                }
            }

            (_, Some(model_name)) => self.resolve_model_or_raw(model_name, reasoning_effort),
        }
    }
}
