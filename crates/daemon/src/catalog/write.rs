//! Publishing the catalog: one transaction over `openbutler_catalog`.
//!
//! Every fetch replaces the whole table in one transaction, so a reader
//! sees either the previous fetch or this one — never a mixture — and the
//! directory never holds a second copy. Legacy `catalog.*` files are swept
//! after a successful publish.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

use super::{CATALOG_FILE, CatalogEntry, CatalogIndex};

/// Writes the catalog as one file and returns the index a reader builds from
/// its header line. The returned value is the same one the next read
/// produces, so the caller can install it without re-reading.
pub fn write_catalog_snapshot(
    data_dir: &Path,
    payload: &Value,
    fetched_at_ms: i64,
) -> Result<CatalogIndex, String> {
    let Value::Object(payload) = payload else {
        return Err("models.dev returned an invalid provider catalog".to_owned());
    };
    let source = match payload.get("providers") {
        Some(Value::Object(providers)) => providers,
        _ => payload,
    };

    fs::create_dir_all(data_dir)
        .map_err(|error| format!("cannot create the catalog directory: {error}"))?;

    // Normalize first: one row per provider, with the counts the index
    // (and its summaries) have always carried.
    let mut rows: Vec<(String, String, i64, i64)> = Vec::new();
    let mut entries: BTreeMap<String, CatalogEntry> = BTreeMap::new();
    for (id, raw) in source {
        let Some(provider) = super::store::normalize_provider(id, raw) else {
            continue;
        };
        let line = serde_json::to_string(&provider)
            .map_err(|error| format!("cannot serialize provider {id}: {error}"))?;
        let models = provider.get("models").and_then(Value::as_object);
        let model_ids: Vec<&String> = models.map(|map| map.keys().collect()).unwrap_or_default();
        let tool_capable_count = model_ids
            .iter()
            .filter(|model_id| {
                models
                    .and_then(|map| map.get(model_id.as_str()))
                    .and_then(|model| model.get("tool_call"))
                    .and_then(Value::as_bool)
                    == Some(true)
            })
            .count();
        entries.insert(
            id.to_owned(),
            CatalogEntry {
                offset: 0,
                length: line.len() as u64,
                model_count: model_ids.len() as u64,
                tool_capable_count: tool_capable_count as u64,
            },
        );
        rows.push((
            id.to_owned(),
            line,
            model_ids.len() as i64,
            tool_capable_count as i64,
        ));
    }

    let fetched_at = iso_from_millis(fetched_at_ms);

    // The staged rename's guarantee, kept: rows replace rows inside one
    // transaction, and the freshness stamp lands with them.
    let connection = crate::ledger::open_writable(data_dir)
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    transaction
        .execute("DELETE FROM openbutler_catalog", [])
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    for (id, line, models, tools) in &rows {
        transaction
            .execute(
                "INSERT INTO openbutler_catalog
                 (provider_id, line, model_count, tool_capable_count)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![id, line, models, tools],
            )
            .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    }
    transaction
        .execute(
            "INSERT INTO openbutler_state (key, value) VALUES ('catalog.fetched_at', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [&fetched_at],
        )
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;
    transaction
        .commit()
        .map_err(|error| format!("cannot publish the catalog: {error}"))?;

    sweep_leftovers(data_dir);
    Ok(CatalogIndex {
        fetched_at,
        body_start: 0,
        entries,
    })
}

/// Removes what earlier layouts left behind: the separate index document and
/// the generation-named data files. The catalog owns the `catalog.*` names in
/// this directory, and nothing else is touched.
fn sweep_leftovers(data_dir: &Path) {
    let Ok(entries) = fs::read_dir(data_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == CATALOG_FILE {
            continue;
        }
        let generation = name.starts_with("catalog.") && name.ends_with(".ndjson");
        let staging = name.starts_with(&format!("{CATALOG_FILE}.")) && name.ends_with(".tmp");
        if name == "catalog-index.json" || generation || staging {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// `Date.parse`-compatible stamp: `2026-11-24T00:13:32.000Z`.
fn iso_from_millis(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|moment| moment.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}
