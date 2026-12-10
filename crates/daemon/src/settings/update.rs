//! `settings.set-update`: the update retrieval switch over the wire.
//!
//! The admin flips patch retrieval from any client - the same settings
//! pair save the host editor uses - so `updateEnabled` never needs a
//! local file write to change. The background check re-reads the switch
//! on every tick, so the next check already honours it; no restart.
//!
//! Payload: `{ "enabled": true | false }`. Anything else is refused
//! before a byte of settings is touched.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use crate::dispatch::Host;

/// Saves `updateEnabled` and answers the stored value.
pub fn handle(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::SetUpdatePayload =
        request.parse().map_err(|error| error.to_string())?;
    let enabled = payload.enabled;
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    loaded.store.update_enabled = Some(enabled);
    crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
    host.reload_settings(data_dir)
        .map_err(|error| error.to_string())?;
    Ok(json!({ "enabled": enabled }))
}
