//! `catalog.listToolModels`: the models a tool-using turn can run on - the
//! host's answer behind `openbutler --list-models`.
//!
//! Sources (read 2026-11-27): `cli-main.ts` `runListModels` (L544-578) and
//! the 200-row default (L89), `provider/registry.ts` `listCatalogModels`
//! (L992) and `toolCallMode` (L952).
//!
//! One divergence, deliberate: the source's help line promised "models that
//! can call tools" while its table listed every catalog model. The promise is
//! kept here - a catalog `tool_call: false` is out, `true` is in, and an
//! absent flag stays only for a settings-only provider that carries a
//! package, which is the source's own `toolCallMode` rule for a provider the
//! catalog does not know. Rows, counts, the slice and the narrowing sentence
//! are composed here; the client prints and decides nothing.

use std::collections::BTreeSet;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payload::{require_integer, require_string};
use serde_json::{Value, json};

use super::Host;
use crate::catalog::{ProviderSource, ResolvedModel, ResolvedProvider, resolve_model_row};
use crate::shape::{screen_line, section_line, table_lines};

/// Rows a run prints before asking for a narrower filter (source L89).
const DEFAULT_LIMIT: u64 = 200;
/// The source's `Number.isInteger` window for `--limit`.
const MAX_LIMIT: u64 = 100_000;

/// One row: the provider id, the model id and the display name.
struct Row {
    provider: String,
    model: String,
    name: String,
}

/// Builds the answer. `Err` carries a client-visible sentence.
pub fn list_tool_models(host: &Host, request: &DaemonRequest) -> Result<Value, String> {
    let wanted_provider = optional_string(request, "provider", 128)?;
    let filter = optional_string(request, "filter", 256)?;
    let limit = optional_integer(request, "limit")?.unwrap_or(DEFAULT_LIMIT);
    let limit = if limit == 0 { DEFAULT_LIMIT } else { limit };

    // A host with no catalog in hand cannot answer; a download in flight is
    // started on the first ask, the pickers' rule (catalog_pick.rs).
    let Some(catalog) = host.catalog() else {
        return Ok(unavailable_lines(false));
    };
    if !catalog.is_loaded() {
        return Ok(unavailable_lines(host.warm_catalog()));
    }

    let guard = host.settings();
    let Some(loaded) = guard.as_ref() else {
        return Ok(configure_first());
    };
    let revision = loaded.revision.as_deref().unwrap_or("");
    let view = catalog.view(&loaded.store, revision);
    if view.providers.is_empty() {
        return Ok(configure_first());
    }

    let mut rows: Vec<Row> = Vec::new();
    for entry in &view.providers {
        if wanted_provider
            .as_deref()
            .is_some_and(|wanted| wanted != entry.id)
        {
            continue;
        }
        let catalog_provider = catalog.get_provider(&entry.id);
        let state = loaded.store.providers.get(&entry.id);
        let mut seen: BTreeSet<String> = BTreeSet::new();
        if let Some(catalog_provider) = catalog_provider.as_ref() {
            for model_id in catalog_provider.models.keys() {
                let spec = state
                    .and_then(|state| state.model_specs.as_ref())
                    .and_then(|specs| specs.get(model_id));
                let model = resolve_model_row(model_id, Some(catalog_provider), spec);
                seen.insert(model.id.clone());
                if can_use_tools(&model, entry) {
                    rows.push(row(entry, &model));
                }
            }
        }
        // Registered models the catalog does not carry: the operator's own
        // ids are a list too, and an added model is never invisible.
        for model in &entry.models {
            if seen.contains(&model.id) {
                continue;
            }
            if can_use_tools(model, entry) {
                rows.push(row(entry, model));
            }
        }
    }

    let total = rows.len();
    let needle = filter.as_deref().unwrap_or("").to_lowercase();
    let matched: Vec<&Row> = rows
        .iter()
        .filter(|row| {
            needle.is_empty()
                || format!("{}/{}", row.provider, row.model)
                    .to_lowercase()
                    .contains(&needle)
        })
        .collect();
    let shown: Vec<Vec<String>> = matched
        .iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|row| vec![row.provider.clone(), row.model.clone(), row.name.clone()])
        .collect();

    let mut lines = vec![section_line(&format!("Models ({total})"))];
    lines.extend(table_lines(&["PROVIDER", "MODEL", "NAME"], &shown));
    if u64::try_from(matched.len()).unwrap_or(u64::MAX) > limit {
        lines.push(screen_line("plain", ""));
        lines.push(screen_line(
            "info",
            format!(
                "{} models match; showing {limit}. Narrow it with --filter <term>, or raise the cap with --limit <n>.",
                matched.len()
            ),
        ));
    }

    Ok(json!({
        "lines": lines,
        "total": total,
        "shown": shown.len(),
        "limit": limit,
    }))
}

/// `toolCallMode` (registry.ts L952): a catalog flag decides; an absent flag
/// counts as native only for a settings-only provider with a package.
fn can_use_tools(model: &ResolvedModel, provider: &ResolvedProvider) -> bool {
    match model.tool_call {
        Some(flag) => flag,
        None => provider.source == ProviderSource::Settings && provider.npm.is_some(),
    }
}

fn row(provider: &ResolvedProvider, model: &ResolvedModel) -> Row {
    Row {
        provider: provider.id.clone(),
        model: model.id.clone(),
        name: model.name.clone(),
    }
}

fn unavailable_lines(loading: bool) -> Value {
    let sentence = if loading {
        "The catalog is downloading; ask again in a moment."
    } else {
        "The model catalog is not available on this host."
    };
    json!({ "lines": [screen_line("warn", sentence)], "total": 0, "shown": 0, "limit": DEFAULT_LIMIT })
}

/// The source's L548 sentence, verbatim.
fn configure_first() -> Value {
    json!({
        "lines": [screen_line("warn", "Configure a provider first: openbutler setup")],
        "total": 0,
        "shown": 0,
        "limit": DEFAULT_LIMIT,
    })
}

fn optional_string(
    request: &DaemonRequest,
    key: &'static str,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    match request.payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        value => require_string(value, key, max_bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
    }
}

fn optional_integer(request: &DaemonRequest, key: &'static str) -> Result<Option<u64>, String> {
    match request.payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        value => require_integer(value, key, 0, MAX_LIMIT)
            .map(Some)
            .map_err(|error| error.to_string()),
    }
}
