//! `settings.setup` / `settings.setup.review`: the provider save and its read.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};

use super::super::{DispatchState, Host, audit_event, failure, success};

pub(crate) fn setup_review(request: &DaemonRequest) -> DaemonResponse {
    match crate::settings::setup::review(request) {
        Ok(payload) => success(request, payload),
        Err(error) => failure(request, error),
    }
}

/// The provider save writes the same secret store `keys.add` writes. Both are
/// open to a signed-in remote session: the admin account is the trust
/// boundary, so a remote admin configures the host it owns. The
/// local-only rule that remains covers identity and process control
/// (`logs.tail`, `mcp.manage` add, `sessions.prune`).
pub(crate) fn models(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::settings::models::handle(host, data_dir, request) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.settings_changed",
                "models",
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
                "models",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}

pub(crate) fn setup(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::settings::setup::handle(host, data_dir, request) {
        Ok(payload) => {
            audit_event(data_dir, state, "audit.settings_changed", "setup", "ok", "");
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.settings_changed",
                "setup",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}
