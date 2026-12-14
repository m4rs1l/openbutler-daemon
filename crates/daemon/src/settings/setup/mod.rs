//! `settings.setup` — provider upserts and removals in one atomic save.
//!
//! Backend-owned: the CLI sends one-shot answers and the daemon
//! performs the write: removals first (provider, order slot, secrets
//! entry and credential-store slots), then upserts (non-empty keys
//! replace, an empty key list leaves credentials untouched, `url`
//! trims to absent, `npm` optional, `enabled` defaults true), then
//! one journaled pair save and a reload. There is no default
//! provider or model anywhere in this contract.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use super::schema::ProviderState;
use super::{ProviderSecrets, SettingsReloader};

/// One setup payload parsed into what the caller sent. `review` and
/// `handle` share this parse, so the screen can never show a set the save
/// would refuse (or refuse one it would accept).
struct SetupPayload {
    entries: Vec<SetupEntry>,
    remove_providers: Vec<String>,
}

/// The Review block: a blank line, the section bar, one bullet per
/// provider. Composed here because the layout is a decision the
/// client must not make.
pub fn review(request: &DaemonRequest) -> Result<Value, String> {
    let SetupPayload { entries, .. } = parse_payload(&request.payload)?;
    Ok(json!({ "lines": review_lines(&entries) }))
}

/// The review lines (`cli/setup.ts` render, moved to the host under the
/// backend-owned rule): `· on {id}{ *} — {n} key(s)` per provider, with
/// the empty set answered by the source's own sentence.
fn review_lines(entries: &[SetupEntry]) -> Vec<Value> {
    let mut lines = vec![
        crate::shape::screen_line("plain", ""),
        crate::shape::section_line("Review"),
    ];
    if entries.is_empty() {
        lines.push(crate::shape::screen_line(
            "plain",
            "  \u{00b7} no provider configured",
        ));
    } else {
        for entry in entries {
            let count = if entry.keys.len() == 1 {
                "1 key".to_owned()
            } else {
                format!("{} keys", entry.keys.len())
            };
            lines.push(crate::shape::screen_line(
                "plain",
                format!("  \u{00b7} on {} \u{2014} {count}", entry.id),
            ));
        }
    }
    lines.push(crate::shape::screen_line("plain", ""));
    lines
}

/// Applies a setup payload and saves both documents atomically.
pub fn handle(
    host: &dyn SettingsReloader,
    data_dir: &Path,
    request: &DaemonRequest,
) -> Result<Value, String> {
    let SetupPayload {
        entries,
        remove_providers,
    } = parse_payload(&request.payload)?;
    // A save with nothing to upsert or remove is a shape error, same
    // sentence the array gate uses; review may still show the empty set.
    if entries.is_empty() && remove_providers.is_empty() {
        return Err("settings.setup providers must be an array of at most 32 entries.".to_owned());
    }

    crate::settings::transact_settings_with_secrets(data_dir, host, |loaded, secrets| {
        // Removals land first: a provider named in both lists ends the
        // call present (the upsert below re-creates it), never silently
        // half-deleted. Store slots die descending, like `keys.remove`:
        // the file-backend Vec shifts under a forward delete.
        for id in &remove_providers {
            if let Some(state) = loaded.store.providers.remove(id) {
                let mut backend = crate::keys::backend(data_dir);
                for slot in state.key_slots.iter().rev() {
                    backend
                        .delete(&crate::keys::account::provider_key(id, *slot))
                        .map_err(|error| error.to_string())?;
                }
            }
            secrets.providers.remove(id);
            loaded.store.provider_order.retain(|held| held != id);
        }

        for entry in &entries {
            // `withProviderFields` (settings.ts L298): enabled defaults true
            // and survives, keys are replaced, every other field comes from
            // the incoming patch when present and from the previous provider
            // otherwise.
            let mut provider =
                loaded
                    .store
                    .providers
                    .get(&entry.id)
                    .cloned()
                    .unwrap_or(ProviderState {
                        enabled: true,
                        keys: Vec::new(),
                        key_slots: Vec::new(),
                        models: None,
                        url: None,
                        npm: None,
                        options: None,
                        routing: None,
                        model_routing: None,
                        payload: None,
                        model_specs: None,
                    });
            // An empty key list leaves credentials untouched: a
            // keyless upsert (endpoint-only entry) must never wipe the
            // keys an existing provider already holds.
            if !entry.keys.is_empty() {
                provider.keys.clone_from(&entry.keys);
            }
            if let Some(url) = &entry.url {
                provider.url = Some(url.clone());
            }
            if let Some(npm) = &entry.npm {
                provider.npm = Some(npm.clone());
            }
            if !entry.keys.is_empty() {
                secrets.providers.insert(
                    entry.id.clone(),
                    ProviderSecrets {
                        keys: entry.keys.clone(),
                    },
                );
            }
            loaded.store.providers.insert(entry.id.clone(), provider);
            if !loaded.store.provider_order.contains(&entry.id) {
                loaded.store.provider_order.push(entry.id.clone());
            }
        }
        // The sentence is composed here: clients render the host's own
        // words for what the save did, never recompose them.
        let mut sentences: Vec<String> = Vec::new();
        if !remove_providers.is_empty() {
            sentences.push(format!(
                "Removed provider{} {}.",
                if remove_providers.len() > 1 { "s" } else { "" },
                remove_providers.join(", ")
            ));
        }
        if !entries.is_empty() {
            let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
            sentences.push(format!(
                "Configured provider{} {}.",
                if ids.len() > 1 { "s" } else { "" },
                ids.join(", ")
            ));
        }
        Ok((
            json!({
                "sentence": sentences.join(" "),
                "settingsFile": data_dir.join("settings.yaml").display().to_string(),
                "configFile": super::config_path(data_dir).display().to_string(),
            }),
            true,
        ))
    })
}

/// The payload shape both `review` and `handle` accept: at most 32
/// providers, each with a bounded id, 0..=16 unique non-empty keys
/// (absent or empty leaves the provider's credentials untouched),
/// an optional URL and an optional npm package; plus
/// `removeProviders` ids deleted before the upserts apply.
fn parse_payload(payload: &serde_json::Map<String, Value>) -> Result<SetupPayload, String> {
    const PROVIDERS_ERROR: &str =
        "settings.setup providers must be an array of at most 32 entries.";
    let providers = match payload.get("providers") {
        Some(Value::Array(providers)) if providers.len() <= 32 => providers,
        _ => return Err(PROVIDERS_ERROR.to_owned()),
    };
    let remove_providers = parse_id_list(payload.get("removeProviders"))?;

    let mut entries: Vec<SetupEntry> = Vec::with_capacity(providers.len());
    let mut seen_ids = std::collections::HashSet::new();
    for (index, raw) in providers.iter().enumerate() {
        let record = raw
            .as_object()
            .ok_or_else(|| format!("providers[{index}] must be a mapping with id and keys."))?;
        let id = record
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty() && crate::shape::js_len(id) <= 256)
            .ok_or_else(|| {
                format!("providers[{index}].id must be a non-empty string under 256 bytes.")
            })?
            .to_owned();
        // One entry per provider: the merge keeps the last value for a
        // repeated id, which would silently drop the earlier entry's keys.
        if !seen_ids.insert(id.clone()) {
            return Err("settings.setup providers must have unique ids.".to_owned());
        }
        // Absent or empty keys is an endpoint-only upsert: the
        // provider's credentials stay exactly as they were.
        let keys: Vec<Value> = match record.get("keys") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(keys)) if keys.len() <= 16 => keys.clone(),
            _ => {
                return Err(format!(
                    "providers[{index}].keys must be an array of at most 16 strings under 4096 bytes each."
                ));
            }
        };
        let mut parsed_keys = Vec::with_capacity(keys.len());
        for key in &keys {
            let key = key
                .as_str()
                .filter(|key| !key.trim().is_empty() && crate::shape::js_len(key) <= 4096)
                .ok_or_else(|| {
                    format!(
                        "providers[{index}].keys must be a non-empty array of at most 16 strings under 4096 bytes each."
                    )
                })?;
            parsed_keys.push(key.trim().to_owned());
        }
        // One key is one credential: a repeated entry is dropped here, the
        // same rule `keys.add` applies, so the store's shape never depends on
        // which client wrote it.
        let mut seen = std::collections::HashSet::new();
        parsed_keys.retain(|key| seen.insert(key.clone()));
        let url = match record.get("url") {
            None | Some(Value::Null) => None,
            Some(Value::String(url)) if crate::shape::js_len(url) <= 2048 => {
                let trimmed = url.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => {
                return Err(format!(
                    "providers[{index}].url must be a string under 2048 bytes."
                ));
            }
        };
        let npm = match record.get("npm") {
            None | Some(Value::Null) => None,
            Some(Value::String(npm)) if crate::shape::js_len(npm) <= 256 => {
                let trimmed = npm.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => {
                return Err(format!(
                    "providers[{index}].npm must be a string under 256 bytes."
                ));
            }
        };
        entries.push(SetupEntry {
            id,
            keys: parsed_keys,
            url,
            npm,
        });
    }
    Ok(SetupPayload {
        entries,
        remove_providers,
    })
}

/// One provider upsert: a non-empty key list replaces whatever the
/// store held; an empty one leaves credentials untouched.
struct SetupEntry {
    id: String,
    keys: Vec<String>,
    url: Option<String>,
    npm: Option<String>,
}

/// The `removeProviders` list: absent is empty, otherwise at most
/// 32 bounded non-empty id strings.
fn parse_id_list(raw: Option<&Value>) -> Result<Vec<String>, String> {
    const ERROR: &str = "removeProviders must be an array of at most 32 provider ids.";
    match raw {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) if items.len() <= 32 => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                let id = item
                    .as_str()
                    .filter(|id| !id.trim().is_empty() && crate::shape::js_len(id) <= 256)
                    .ok_or_else(|| ERROR.to_owned())?;
                ids.push(id.trim().to_owned());
            }
            Ok(ids)
        }
        Some(_) => Err(ERROR.to_owned()),
    }
}
