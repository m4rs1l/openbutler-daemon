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

use crate::settings::SettingsReloader;

/// Saves `updateEnabled` and answers the stored value.
pub fn handle(
    host: &dyn SettingsReloader,
    data_dir: &Path,
    request: &DaemonRequest,
) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::SetUpdatePayload =
        request.parse().map_err(|error| error.to_string())?;
    let enabled = payload.enabled;
    crate::settings::transact_settings(data_dir, host, |loaded| {
        loaded.store.update_enabled = Some(enabled);
        Ok((json!({ "enabled": enabled }), true))
    })
}
