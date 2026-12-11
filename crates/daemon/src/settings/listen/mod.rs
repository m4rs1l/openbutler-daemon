//! `settings.set-listen`: the saved remote-listener preference.
//!
//! Source: `cli-main.ts` L1783-1798 (`listenPreference`): `--listen` is
//! validated *before* anything is written or spawned, and `--no-listen`
//! clears it. The write is the daemon's — backend-owned: the source wrote
//! settings from the CLI process, and this client never touches files.
//!
//! Payload: `{ "listen": "<host:port>" }` saves, `{ "listen": null }`
//! clears. The refusal wording is the listen-target rule's own
//! (`listen_target.rs`), the same rule the daemon binds by, so a saved
//! target can never be one the host would refuse to bind.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::{Value, json};

use crate::dispatch::Host;
use crate::listen_target::parse_listen_target;
use crate::settings::schema::DaemonSettings;

/// Saves or clears `daemon.listen` and answers the stored value.
pub fn handle(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: openbutler_protocol::payloads::identity::SetListenPayload =
        request.parse().map_err(|error| error.to_string())?;
    let listen = match payload.listen {
        Some(text) => {
            parse_listen_target(&text).map_err(|error| error.to_string())?;
            Some(text)
        }
        None => None,
    };
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    let agent_sandbox = loaded
        .store
        .daemon
        .as_ref()
        .and_then(|daemon| daemon.agent_sandbox);
    loaded.store.daemon = listen.clone().map(|value| DaemonSettings {
        listen: Some(value),
        agent_sandbox,
    });
    crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
    host.reload_settings(data_dir)
        .map_err(|error| error.to_string())?;
    Ok(json!({ "listen": listen }))
}
