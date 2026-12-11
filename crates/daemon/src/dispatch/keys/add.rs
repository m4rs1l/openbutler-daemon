//! `keys.add`: the store write, audited under `audit.key_changed`.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

use super::super::{DispatchState, Host, audit_event, failure, success};

/// The provider a key action named (audit evidence target); absent when
/// the payload carried none.
pub(super) fn key_target(request: &DaemonRequest) -> &str {
    request
        .payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub(crate) fn add_arm(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match super::add(host, data_dir, request) {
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
