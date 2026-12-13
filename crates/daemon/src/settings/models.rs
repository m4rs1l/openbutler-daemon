//! `settings.models`: add or remove one model id on a provider's own
//! saved model list. The list is the operator's declarations on top of
//! the catalog; the same caps and dedupe the settings schema enforces
//! on load apply here at write time.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payloads::identity::SettingsModelsPayload;
use serde_json::{Value, json};

use super::{load_secrets, load_settings, remember_provider_model, save_settings_with_secrets};
use crate::dispatch::Host;

/// Applies one model add/remove and saves both documents atomically.
/// The answer carries the sentence the client prints and the settings
/// file path, like `settings.setup`.
pub fn handle(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: SettingsModelsPayload = request.parse().map_err(|error| error.to_string())?;
    let model = payload.model.trim().to_owned();

    let mut loaded = load_settings(data_dir).map_err(|error| error.to_string())?;
    let secrets = load_secrets(data_dir).map_err(|error| error.to_string())?;

    let unknown = || {
        format!(
            "Unknown provider \"{}\". Add it first with: openbutler providers add {}",
            payload.provider, payload.provider
        )
    };
    let already = {
        let Some(provider) = loaded.store.providers.get(&payload.provider) else {
            return Err(unknown());
        };
        provider
            .models
            .as_ref()
            .is_some_and(|models| models.iter().any(|saved| saved == &model))
    };

    let mut changed = false;
    let sentence = if payload.command == "add" {
        if already {
            format!("{model} is already configured for {}.", payload.provider)
        } else {
            // The shared append: trims, dedupes, and refuses past the
            // 512-model cap with the settings sentence.
            remember_provider_model(&mut loaded.store, &payload.provider, &model)?;
            changed = true;
            format!("{model} is now configured for {}.", payload.provider)
        }
    } else {
        let Some(provider) = loaded.store.providers.get_mut(&payload.provider) else {
            return Err(unknown());
        };
        match provider.models.as_mut() {
            Some(models) if models.iter().any(|saved| saved == &model) => {
                models.retain(|saved| saved != &model);
                changed = true;
                format!("{model} removed from {}.", payload.provider)
            }
            _ => format!("{model} is not configured for {}.", payload.provider),
        }
    };

    if changed {
        save_settings_with_secrets(data_dir, &mut loaded, &secrets)
            .map_err(|error| error.to_string())?;
        host.reload_settings(data_dir)
            .map_err(|error| error.to_string())?;
    }

    Ok(json!({
        "sentence": sentence,
        "provider": payload.provider,
        "model": model,
        "settingsFile": data_dir.join("settings.yaml").display().to_string(),
        "configFile": super::config_path(data_dir).display().to_string(),
    }))
}
