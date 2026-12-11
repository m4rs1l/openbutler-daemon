//! `settings.set-trusted-paths`: the exception list, audited.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};

use super::super::{DispatchState, Host, audit_event, failure, success};

pub(crate) fn trusted_paths(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::settings::trusted_paths::handle(host, data_dir, request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.settings_changed",
                "trusted-paths",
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
                "trusted-paths",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}
