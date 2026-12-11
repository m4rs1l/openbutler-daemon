//! `keys.remove`: the store removal, audited under `audit.key_changed`.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};

use super::super::{DispatchState, Host, audit_event, failure, success};
use super::add::key_target;

pub(crate) fn remove_arm(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match super::remove(host, data_dir, request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.key_changed",
                key_target(request),
                "ok",
                "",
            );
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.key_changed",
                key_target(request),
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}
