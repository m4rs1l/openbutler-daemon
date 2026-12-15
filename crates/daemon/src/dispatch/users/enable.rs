//! `user.enable`: bring the account back, and its computer with it.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

use super::super::{DispatchState, audit_event, failure, success, username_target};

pub(crate) fn enable_account(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
    logger: &crate::logging::Logger,
) -> DaemonResponse {
    let username = request
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
    let account_id = crate::store::users::UserStore::new(data_dir).id_of(&username);
    // Feature on: same fail-closed shape as disable — resolve
    // and prove the plane before the account comes back.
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
            "audit.user_enabled",
            username_target(request),
            "failed",
            &error,
        );
        failure(request, error)
    } else {
        match super::enable(data_dir, request) {
            Ok(payload) => {
                // Back again: the account's container comes back now,
                // not on its first call (the cold-start rule holds
                // both ways).
                if on
                    && let Ok(account_id) = &account_id
                    && let Err(error) =
                        crate::sandbox::lifecycle::ensure_account(data_dir, account_id, on, logger)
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
                    "audit.user_enabled",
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
                    "audit.user_enabled",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        }
    }
}
