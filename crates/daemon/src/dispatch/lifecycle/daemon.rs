//! `daemon.enable` / `daemon.update` / `daemon.disable` over dispatch.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

use super::super::{DispatchState, Host, audit_event, failure, success};
use crate::dispatch::update;

pub(crate) fn enable(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The login entry: a machine change the host owns, so the host
    // writes it - the foreign-value guard, the unit text and the Run
    // command line all live beside the process that registers them.
    match super::super::autostart::install(request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.autostart_changed",
                "enable",
                "ok",
                "",
            );
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.autostart_changed",
                "enable",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}

pub(crate) fn update(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The update pipeline: synchronized check, staged swap and the
    // self-restart, all on this host - the operator only asks.
    match update::update_blocking(host, data_dir, state, crate::update::RELEASES_URL) {
        Ok(done) => {
            let event = done.audit_event();
            let code = done.audit_code().to_owned();
            audit_event(data_dir, state, event, "daemon.update", "ok", &code);
            success(request, json!({ "sentence": done.sentence() }))
        }
        Err(err) => {
            audit_event(
                data_dir,
                state,
                err.event,
                "daemon.update",
                "failed",
                &err.message,
            );
            failure(request, err.message)
        }
    }
}

pub(crate) fn disable(request: &DaemonRequest) -> DaemonResponse {
    // The machine change lives on the control plane now; this door
    // only points there (a stale client may still ask).
    failure(
        request,
        "The login entry is removed through the control plane: openbutler daemon uninstall."
            .to_owned(),
    )
}
