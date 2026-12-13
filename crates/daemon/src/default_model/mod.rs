//! Which model a role-bound surface (auto-review, custodian) starts
//! on: the role's explicit assignment when it is still usable.
//!
//! There is no default provider or model anywhere in this build: a
//! session carries the pair it was opened with, and a role caller
//! falls back to that session's own pair. Nothing here writes
//! settings.
//!
//! Sources (read 2026-11-24): `model-roles.ts` L58-68
//! (`resolveRoleModel`), `provider/registry.ts` L965-1006
//! (`providerIsConfigured`, `modelIsUsable`, `toolCallMode`) and
//! `settings.ts` L555 (`hasCredential`).

use crate::catalog::CatalogStore;
use crate::settings::schema::{ProviderState, SettingsStore};

/// Where a role-model answer came from (`DefaultModelChoice.source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultSource {
    /// A role assignment (`roles.<role>`).
    Role,
}

impl DefaultSource {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            DefaultSource::Role => "role",
        }
    }
}

/// One default-model answer (`DefaultModelChoice`, default-model.ts L16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultModelChoice {
    /// The provider that would serve the run.
    pub provider_id: String,
    /// The model that would serve the run.
    pub model_id: String,
    /// Which rule produced the answer.
    pub source: DefaultSource,
    /// Requests behind an automatic choice; `None` for a fixed pair.
    pub requests: Option<u64>,
}

/// `hasCredential` (settings.ts L555): a saved key or an options block — a
/// provider that signs its own requests (AWS) or reads a service account
/// (Vertex) is configured the moment its options exist.
pub fn has_credential(state: Option<&ProviderState>) -> bool {
    let Some(state) = state else {
        return false;
    };
    !state.keys.is_empty()
        || state
            .options
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .is_some_and(|options| !options.is_empty())
}

/// `providerIsConfigured` (registry.ts L965): a saved credential, or a
/// catalog-declared environment variable that is already set.
pub fn provider_is_configured(
    provider_id: &str,
    state: Option<&ProviderState>,
    catalog: Option<&CatalogStore>,
) -> bool {
    if has_credential(state) {
        return true;
    }
    let Some(catalog) = catalog else {
        return false;
    };
    catalog
        .get_provider(provider_id)
        .and_then(|provider| provider.env)
        .is_some_and(|names| {
            names.iter().any(|name| {
                std::env::var(name)
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false)
            })
        })
}

/// `modelIsUsable` (registry.ts L975): a named model whose provider is
/// enabled and configured, and that has a source of truth — the catalog, or
/// the operator's own endpoint/model declaration.
pub fn model_is_usable(
    settings: &SettingsStore,
    catalog: Option<&CatalogStore>,
    provider_id: &str,
    model_id: &str,
) -> bool {
    if provider_id.is_empty() || model_id.is_empty() {
        return false;
    }
    let Some(state) = settings.providers.get(provider_id) else {
        return false;
    };
    if !state.enabled || !provider_is_configured(provider_id, Some(state), catalog) {
        return false;
    }
    let custom = state.npm.is_some() || state.url.is_some();
    let loaded = catalog.is_some_and(CatalogStore::is_loaded);
    loaded || custom
}

/// The model a run on `role` uses for its own calls: the assignment
/// when the owner made one and it is still usable, otherwise `None`
/// and the caller falls back to the session's own pair. There is no
/// default chain behind a role.
///
/// The legacy single-purpose fields (`autoReviewProvider`/`Model`,
/// `custodian.provider`/`model`) need no separate branch here: `parse_store`
/// already folds them into `roles` at read time (schema/mod.rs).
pub fn resolve_role_model(
    settings: &SettingsStore,
    catalog: Option<&CatalogStore>,
    role: &str,
) -> Option<DefaultModelChoice> {
    let binding = settings.roles.as_ref().and_then(|roles| roles.get(role))?;
    model_is_usable(settings, catalog, &binding.provider, &binding.model).then(|| {
        DefaultModelChoice {
            provider_id: binding.provider.clone(),
            model_id: binding.model.clone(),
            source: DefaultSource::Role,
            requests: None,
        }
    })
}
