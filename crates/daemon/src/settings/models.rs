//! `settings.models`: add or remove one model id on a provider's own
//! saved model list. The list is the operator's declarations on top of
//! the catalog; the same caps and dedupe the settings schema enforces
//! on load apply here at write time.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payloads::identity::SettingsModelsPayload;
use serde_json::{Value, json};

use super::{SettingsReloader, remember_provider_model};

/// Applies one model add/remove and saves both documents atomically.
/// The answer carries the sentence the client prints and the settings
/// file path, like `settings.setup`.
pub fn handle(
    host: &dyn SettingsReloader,
    data_dir: &Path,
    request: &DaemonRequest,
) -> Result<Value, String> {
    let payload: SettingsModelsPayload = request.parse().map_err(|error| error.to_string())?;
    let model = payload.model.trim().to_owned();

    crate::settings::transact_settings_with_secrets(data_dir, host, |loaded, _secrets| {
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

        Ok((
            json!({
                "sentence": sentence,
                "provider": payload.provider,
                "model": model,
                "settingsFile": data_dir.join("settings.yaml").display().to_string(),
                "configFile": super::config_path(data_dir).display().to_string(),
            }),
            changed,
        ))
    })
}
