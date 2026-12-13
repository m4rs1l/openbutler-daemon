//! `keys.list` / `keys.add` / `keys.remove`: the provider key store.
//!
//! Source: `cli/keys.ts` (read 2026-11-26) — `describeProviderKeys`,
//! `classifyKeysTarget`, `addProviderKeys`, `removeProviderKeys`. The
//! source read and wrote `config.yaml` from the CLI process; the store is
//! the daemon's here, so `keys list` answers display fragments (…tails,
//! never a key) and `keys add`/`keys remove` are the only writers — and
//! session is the trust boundary: a signed-in remote session may write them,
//! while the credential-free surfaces (`logs.tail`,
//! `sessions.prune`) stay local-only.
//!
//! Keys arrive in the payload because the masked prompt runs where the
//! terminal is; they are never echoed back — the answer carries a count.
//! The write goes through the secrets document (`config.yaml` is built
//! from it, not re-read), the same path `settings.setup` uses.

mod add;
mod remove;

pub(super) use add::add_arm;
pub(super) use remove::remove_arm;

use std::collections::BTreeSet;
use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use super::Host;
use crate::settings::schema::{ProviderSecrets, ProviderState};
use crate::shape::{screen_line, table_lines};

/// One row per configured provider, in `providerOrder` then id order —
/// `describeProviderKeys`, with `…tail` display fragments.
pub fn list(host: &Host) -> Result<Value, String> {
    let settings = host.settings();
    let Some(loaded) = settings.as_ref() else {
        return Err("settings are not loaded".to_owned());
    };
    let store = &loaded.store;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut rows: Vec<Value> = Vec::new();
    for id in store.provider_order.iter().chain(store.providers.keys()) {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(state) = store.providers.get(id) else {
            continue;
        };
        rows.push(json!({
            "id": id,
            "enabled": state.enabled,
            "keyCount": state.keys.len(),
            "tails": state.keys.iter().map(|key| format!("…{}", tail(key))).collect::<Vec<_>>(),
        }));
    }
    // The screen, composed here: the table, or the source's two empty
    // lines. A client prints it.
    let lines: Vec<Value> = if rows.is_empty() {
        vec![
            screen_line("info", "No provider is configured."),
            screen_line("info", "Add one with: openbutler keys add <provider>"),
        ]
    } else {
        let table: Vec<Vec<String>> = rows
            .iter()
            .map(|row| {
                vec![
                    row["id"].as_str().unwrap_or("").to_owned(),
                    if row["enabled"].as_bool().unwrap_or(false) {
                        "on"
                    } else {
                        "off"
                    }
                    .to_owned(),
                    row["keyCount"].as_u64().unwrap_or(0).to_string(),
                    row["tails"]
                        .as_array()
                        .map(|tails| {
                            tails
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default(),
                ]
            })
            .collect();
        table_lines(&["PROVIDER", "STATE", "KEYS", "ENDING"], &table)
    };
    Ok(json!({ "providers": rows, "lines": lines }))
}

/// Appends keys to a provider (`addProviderKeys`): trimmed, empties
/// dropped, duplicates skipped, the entry created enabled when missing.
pub fn add(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::KeysAddPayload =
        request.parse().map_err(|error| error.to_string())?;
    let provider = payload.provider;
    let keys = payload.keys;
    classify(host, data_dir, &provider)?;
    let normalized: Vec<String> = keys
        .into_iter()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .collect();
    if normalized.is_empty() {
        return Ok(json!({
            "provider": provider,
            "added": 0,
            "lines": [screen_line("info", "Nothing added.")]
        }));
    }
    let loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    let secrets = crate::settings::load_secrets(data_dir).map_err(|error| error.to_string())?;
    // The legacy document may still hold this provider's values; they
    // move into the store on this write (the boot migration walks the
    // rest).
    let legacy = secrets
        .providers
        .get(&provider)
        .map(|entry| entry.keys.clone())
        .unwrap_or_default();
    let template = loaded
        .store
        .providers
        .get(&provider)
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
    let mut store = crate::keys::backend(data_dir);
    let mut merged: Vec<String> = Vec::new();
    // A store read failure aborts the add before anything is
    // rewritten: dropping the unreadable key here and then
    // re-densifying slots would persist the loss.
    for slot in 0..template.key_slots.len() {
        match store.get(&crate::keys::account::provider_key(&provider, slot)) {
            Ok(Some(value)) => merged.push(value),
            Ok(None) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    for key in legacy {
        if !merged.contains(&key) {
            merged.push(key);
        }
    }
    let before = merged.len();
    for key in normalized {
        if !merged.contains(&key) {
            merged.push(key);
        }
    }
    let added = merged.len() - before;
    for (slot, value) in merged.iter().enumerate() {
        store
            .set(&crate::keys::account::provider_key(&provider, slot), value)
            .map_err(|error| error.to_string())?;
    }
    // The file backend's own write bumps the pair revision; re-read
    // both halves so the final save is not stale. With the file
    // backend the re-read carries the values just written; only the
    // native store leaves this provider's values in the file.
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    let mut secrets = crate::settings::load_secrets(data_dir).map_err(|error| error.to_string())?;
    let mut state = loaded
        .store
        .providers
        .get(&provider)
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
    state.keys = merged;
    state.key_slots = (0..state.keys.len()).collect();
    loaded.store.providers.insert(provider.clone(), state);
    if !loaded.store.provider_order.contains(&provider) {
        loaded.store.provider_order.push(provider.clone());
    }
    if matches!(
        crate::keys::backend_kind(),
        crate::keys::BackendKind::Native
    ) {
        // The values moved into the platform store; the file copy of
        // this provider leaves with the save.
        secrets
            .providers
            .entry(provider.clone())
            .or_insert_with(|| ProviderSecrets { keys: Vec::new() })
            .keys
            .clear();
    }
    crate::settings::save_settings_with_secrets(data_dir, &mut loaded, &secrets)
        .map_err(|error| error.to_string())?;
    host.reload_settings(data_dir)
        .map_err(|error| error.to_string())?;
    // The screen, composed here: a duplicate must read as the truth
    // it is - the store holds the key, nothing new was written -
    // because "0 keys saved" reads like a failure when the store is
    // perfectly fine (the live-test finding).
    let sentence = if added == 0 {
        format!("{provider}: already stored; nothing new.")
    } else {
        let count = if added == 1 {
            "1 key".to_owned()
        } else {
            format!("{added} keys")
        };
        format!("{provider}: {count} saved to the secret store.")
    };
    Ok(json!({
        "provider": provider,
        "added": added,
        "lines": [screen_line("success", sentence)]
    }))
}

/// Drops every key of a provider, keeping the entry (`removeProviderKeys`).
pub fn remove(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::KeysRemovePayload =
        request.parse().map_err(|error| error.to_string())?;
    let provider = payload.provider;
    classify(host, data_dir, &provider)?;
    let loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    // The roster is the mirror: hydrated from the store after the
    // switch, folded from a legacy file exactly as before.
    let removed = loaded
        .store
        .providers
        .get(&provider)
        .map(|state| state.keys.len())
        .unwrap_or(0);
    if removed == 0 {
        return Ok(json!({
            "provider": provider,
            "removed": 0,
            "lines": [screen_line(
                "info",
                format!("{provider} has no stored keys.")
            )]
        }));
    }
    let mut store = crate::keys::backend(data_dir);
    if let Some(state) = loaded.store.providers.get(&provider) {
        // Descending: the file backend deletes by Vec index, so an
        // ascending pass shifts survivors under the remaining
        // slots and the last delete silently no-ops, stranding a
        // key. Native account-name deletes are order-independent.
        let mut slots = state.key_slots.clone();
        slots.sort_unstable_by(|a, b| b.cmp(a));
        for slot in &slots {
            store
                .delete(&crate::keys::account::provider_key(&provider, *slot))
                .map_err(|error| error.to_string())?;
        }
    }
    // The file backend's own delete bumps the pair revision; re-read
    // both halves so the final save is not stale.
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    let mut secrets = crate::settings::load_secrets(data_dir).map_err(|error| error.to_string())?;
    secrets
        .providers
        .entry(provider.clone())
        .or_insert(ProviderSecrets { keys: Vec::new() })
        .keys
        .clear();
    if let Some(state) = loaded.store.providers.get_mut(&provider) {
        state.keys.clear();
        state.key_slots.clear();
    }
    crate::settings::save_settings_with_secrets(data_dir, &mut loaded, &secrets)
        .map_err(|error| error.to_string())?;
    host.reload_settings(data_dir)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "provider": provider,
        "removed": removed,
        "lines": [screen_line(
            "success",
            format!("{provider}: keys removed. The provider entry itself stays.")
        )]
    }))
}

/// `classifyKeysTarget`: a provider is anything configured or known to the
/// catalog; an MCP server id is a different credential home (refused with
/// the source's sentence); anything else is unknown.
fn classify(host: &Host, data_dir: &Path, provider: &str) -> Result<(), String> {
    let settings = host.settings();
    let Some(loaded) = settings.as_ref() else {
        return Err("settings are not loaded".to_owned());
    };
    let store = &loaded.store;
    if store.providers.contains_key(provider) || catalog_ids(host).contains(provider) {
        return Ok(());
    }
    if crate::settings::mcp::all_server_ids(data_dir).contains(provider) {
        return Err(format!(
            "\"{provider}\" is an MCP server, not a model provider. MCP credentials live in host environment variables referenced by name in the server definition; manage them with openbutler mcp. This store holds model provider API keys only."
        ));
    }
    Err(format!(
        "Unknown provider \"{provider}\". Add it first with: openbutler providers add {provider}."
    ))
}

/// The catalog's provider ids; an unloaded or unreadable catalog degrades
/// to "configured providers only", never to a failure.
fn catalog_ids(host: &Host) -> BTreeSet<String> {
    match host.catalog() {
        Some(catalog) if catalog.is_loaded() => catalog.list_provider_ids().into_iter().collect(),
        _ => BTreeSet::new(),
    }
}

/// The last four characters — the source's `key.slice(-4)`.
fn tail(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}
