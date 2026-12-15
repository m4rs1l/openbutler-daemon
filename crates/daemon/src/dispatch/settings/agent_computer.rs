//! `settings.set-agent-computer`: the runtime feature flag, audited.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};

use super::super::{DispatchState, Host, audit_event, failure, success};

pub(crate) fn agent_computer(
    host: &Host,
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    match crate::settings::agent_computer::handle(host, data_dir, request, &host.logger()) {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.settings_changed",
                "agent-computer",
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
                "agent-computer",
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}
