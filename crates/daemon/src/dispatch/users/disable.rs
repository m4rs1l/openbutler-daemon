//! `user.disable`: sign the account off and stop its computer.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

use super::super::{DispatchState, audit_event, failure, success, username_target};

pub(crate) fn disable_account(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    let username = request
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
    let account_id = crate::store::users::UserStore::new(data_dir).id_of(&username);
    // Feature on: resolve the account and prove the plane
    // answers BEFORE mutating — a missing id or a dead plane
    // refuses the whole op instead of silently skipping the
    // container stop.
    let refusal = if on {
        match &account_id {
            Err(error) => Some(error.to_string()),
            Ok(_) => crate::sandbox::lifecycle::require_agent_computer_ready(data_dir).err(),
        }
    } else {
        None
    };
    if let Some(error) = refusal {
        if account_id.is_err() {
            audit_event(
                data_dir,
                state,
                "audit.sandbox_lifecycle",
                &username,
                "failed",
                &error,
            );
        }
        audit_event(
            data_dir,
            state,
            "audit.user_disabled",
            username_target(request),
            "failed",
            &error,
        );
        failure(request, error)
    } else {
        match super::disable(data_dir, request) {
            Ok(payload) => {
                // Disabled means stopped: the container must not keep
                // running for an account that signed off.
                if on
                    && let Ok(account_id) = &account_id
                    && let Err(error) =
                        crate::sandbox::lifecycle::stop_account(data_dir, account_id, on)
                {
                    audit_event(
                        data_dir,
                        state,
                        "audit.sandbox_lifecycle",
                        account_id,
                        "failed",
                        &error,
                    );
                }
                audit_event(
                    data_dir,
                    state,
                    "audit.user_disabled",
                    username_target(request),
                    "ok",
                    "",
                );
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.user_disabled",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        }
    }
}
