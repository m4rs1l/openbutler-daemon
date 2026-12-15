//! `user.add`: create the account, then its container, audited both ways.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

use super::super::{DispatchState, audit_event, failure, success, username_target};

pub(crate) fn add_account(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
    logger: &crate::logging::Logger,
) -> DaemonResponse {
    // Feature on: docker and the control plane must answer
    // BEFORE the account exists, so an account never stands
    // without its computer while the feature claims on.
    let on = crate::sandbox::lifecycle::agent_computer_on(data_dir);
    if let Err(error) = crate::sandbox::lifecycle::require_agent_computer_ready(data_dir) {
        audit_event(
            data_dir,
            state,
            "audit.user_added",
            username_target(request),
            "failed",
            &error,
        );
        failure(request, error)
    } else {
        match super::add(data_dir, request) {
            Ok(payload) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.user_added",
                    username_target(request),
                    "ok",
                    "",
                );
                // The account's container exists from this moment (owner
                // hard rule: never on first use). A failure is reported,
                // never silent - the account itself stands.
                if let Some(account_id) = payload.get("id").and_then(Value::as_str)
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
                success(request, payload)
            }
            Err(error) => {
                audit_event(
                    data_dir,
                    state,
                    "audit.user_added",
                    username_target(request),
                    "failed",
                    &error,
                );
                failure(request, error)
            }
        }
    }
}
