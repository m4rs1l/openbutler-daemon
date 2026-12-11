//! `settings.set-backup-schedule`: the automatic snapshot switch.
//!
//! The write is the daemon's — backend-owned: the payload grammar is
//! the protocol's, the range rule and the default interval are this
//! module's, and the schedule loop reads the stored setting live.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::payloads::identity::SetBackupSchedulePayload;
use serde_json::{Value, json};

use crate::dispatch::Host;
use crate::settings::schema::BackupScheduleSettings;

/// Saves the schedule and answers the stored switch.
pub fn handle(host: &Host, data_dir: &Path, request: &DaemonRequest) -> Result<Value, String> {
    let payload: SetBackupSchedulePayload = request.parse().map_err(|error| error.to_string())?;
    let every_seconds = payload
        .every_seconds
        .unwrap_or(crate::backup::DEFAULT_EVERY_SECONDS);
    if payload.enabled && every_seconds < crate::backup::MIN_EVERY_SECONDS {
        return Err(format!(
            "everySeconds must be at least {} seconds.",
            crate::backup::MIN_EVERY_SECONDS
        ));
    }
    let mut loaded = crate::settings::load_settings(data_dir).map_err(|error| error.to_string())?;
    let mut daemon = loaded.store.daemon.clone().unwrap_or_default();
    daemon.backup_schedule = Some(BackupScheduleSettings {
        enabled: payload.enabled,
        every_seconds,
    });
    loaded.store.daemon = Some(daemon);
    crate::settings::save_settings(data_dir, &mut loaded).map_err(|error| error.to_string())?;
    host.reload_settings(data_dir)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "enabled": payload.enabled,
        "everySeconds": every_seconds,
        "lines": [crate::shape::screen_line(
            "plain",
            if payload.enabled {
                format!("backup schedule: on (every {every_seconds}s)")
            } else {
                "backup schedule: off".to_owned()
            },
        )],
    }))
}
