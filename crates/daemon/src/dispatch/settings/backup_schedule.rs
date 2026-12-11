//! `settings.set-backup-schedule`: the automatic snapshot switch, audited.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};

use super::super::{DispatchState, Host, audit_event, failure, success};

pub(crate) fn backup_schedule(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::settings::backup_schedule::handle(host, data_dir, request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.settings_changed",
                "backup-schedule",
                "ok",
                "",
            );
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.settings_changed",
                "backup-schedule",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}
