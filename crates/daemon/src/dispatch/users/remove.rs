//! `user.remove`: delete the account and its computer, audited both ways.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

use super::super::{DispatchState, audit_event, failure, success, username_target};

pub(crate) fn remove_account(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The account id must be read BEFORE the delete: `id_of`
    // after the row is gone always misses, which silently
    // skipped the container and tree cleanup (found in live
    // testing - the account went, its sandbox stayed).
    let account_id = request
        .get("username")
        .and_then(Value::as_str)
        .and_then(|username| {
            crate::store::users::UserStore::new(data_dir)
                .id_of(username)
                .ok()
        });
    let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
    if let Err(error) = crate::sandbox::lifecycle::require_agent_computer_ready(data_dir) {
        audit_event(
            data_dir,
            state,
            "audit.user_removed",
            username_target(request),
            "failed",
            &error,
        );
        failure(request, error)
    } else {
        match super::remove(data_dir, request, state.user()) {
            Ok(payload) => {
                if let Some(account_id) = &account_id
                    && let Err(error) =
                        crate::settings::mcp::remove_account_files(data_dir, account_id)
                {
                    audit_event(
                        data_dir,
                        state,
                        "audit.mcp_lifecycle",
                        account_id,
                        "failed",
                        &error,
                    );
                }
                if let Some(account_id) = account_id
                    && let Err(error) =
                        crate::sandbox::lifecycle::remove_account(data_dir, &account_id, on)
                {
                    audit_event(
                        data_dir,
                        state,
                        "audit.sandbox_lifecycle",
                        &account_id,
                        "failed",
                        &error,
                    );
                }
                audit_event(
                    data_dir,
                    state,
                    "audit.user_removed",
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
                    "audit.user_removed",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        }
    }
}
