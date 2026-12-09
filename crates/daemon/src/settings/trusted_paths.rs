//! `settings.set-trusted-paths` - the outside whitelist's write door,
//! the same shape as `settings.set-listen`: validate the list, save
//! through the normal settings document, reload the live copy.

use std::path::Path;

use serde_json::{Value, json};

use openbutler_protocol::DaemonRequest;

use crate::dispatch::Host;

/// The payload half: `paths` must be a list of non-empty absolute
/// paths, or null to clear. Pure so the door's validation is testable
/// without a host.
pub fn parse_paths(payload: &serde_json::Map<String, Value>) -> Result<Vec<String>, String> {
    match payload.get("paths") {
        None => Err("paths must be a list of absolute paths or null.".to_owned()),
        Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut paths = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err("paths must be a list of absolute paths or null.".to_owned());
                };
                if text.is_empty() {
                    return Err("paths entries must be non-empty.".to_owned());
                }
                let candidate = std::path::Path::new(text);
                if !candidate.is_absolute() && !candidate.has_root() {
                    return Err(format!("paths entries must be absolute (got {text:?})."));
                }
                paths.push(text.to_owned());
            }
            Ok(paths)
        }
        Some(_) => Err("paths must be a list of absolute paths or null.".to_owned()),
    }
}

/// Writes the list (`paths: [...]` or `paths: null` to clear). Entries
/// must be non-empty strings; the shape refusal names the field.
pub fn handle(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let paths = parse_paths(&request.payload)?;

    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    loaded.store.trusted_paths = if paths.is_empty() { None } else { Some(paths) };
    crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
    host.reload_settings(data_dir)
        .map_err(|error| error.to_string())?;
    Ok(json!({ "trustedPaths": loaded.store.trusted_paths }))
}
