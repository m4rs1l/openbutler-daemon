//! `device.list` / `device.revoke`: this account's own device sessions.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

use super::super::{
    DispatchState, SESSION_NOT_YOURS, SIGN_IN_FIRST, audit_event, failure, iso_seconds, success,
};

pub(crate) fn list(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The account is the gate, not the door: a pipe connection
    // that signed in shows its own sessions too.
    if state.user().is_empty() {
        failure(request, SIGN_IN_FIRST.to_owned())
    } else {
        if let Err(error) = request.parse::<openbutler_protocol::payloads::DeviceListPayload>() {
            return failure(request, error.to_string());
        }
        let store = crate::auth::SessionStore::new(data_dir);
        match store.list_for_user(state.user(), crate::auth::now_ms()) {
            Ok(sessions) => {
                let current = state.actor();
                let mut rows = Vec::with_capacity(sessions.len());
                let mut lines = Vec::with_capacity(sessions.len() + 1);
                lines.push(crate::shape::screen_line(
                    "plain",
                    format!("{:<10} {}", "sessions:", sessions.len()),
                ));
                for session in &sessions {
                    let is_current = session.id == current;
                    rows.push(json!({
                        "id": session.id,
                        "device": session.device,
                        "createdAt": iso_seconds(session.created_at_ms),
                        "lastSeenAt": iso_seconds(session.last_seen_at_ms),
                        "current": is_current,
                    }));
                    let device = if session.device.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", session.device)
                    };
                    let marker = if is_current { " (current)" } else { "" };
                    lines.push(crate::shape::screen_line(
                        "plain",
                        format!(
                            "  {}{} — since {}, last seen {}{}",
                            session.id,
                            device,
                            iso_seconds(session.created_at_ms),
                            iso_seconds(session.last_seen_at_ms),
                            marker,
                        ),
                    ));
                }
                success(request, json!({ "sessions": rows, "lines": lines }))
            }
            Err(error) => failure(request, error.to_string()),
        }
    }
}

pub(crate) fn revoke(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The account is the gate, not the door (same as the list).
    if state.user().is_empty() {
        failure(request, SIGN_IN_FIRST.to_owned())
    } else {
        let payload: openbutler_protocol::payloads::DeviceRevokePayload = match request.parse() {
            Ok(payload) => payload,
            Err(error) => return failure(request, error.to_string()),
        };
        let session_id = payload.session_id;
        let store = crate::auth::SessionStore::new(data_dir);
        match store.owner(&session_id) {
            Ok(None) => failure(request, "No such device session.".to_owned()),
            Ok(Some(owner)) if owner != state.user() => {
                failure(request, SESSION_NOT_YOURS.to_owned())
            }
            Ok(Some(_)) => match store.revoke(&session_id, crate::auth::now_ms()) {
                Ok(revoked) => {
                    audit_event(
                        data_dir,
                        state,
                        "audit.session_revoked",
                        &session_id,
                        "ok",
                        "",
                    );
                    success(
                        request,
                        json!({
                            "revoked": revoked,
                            "lines": [crate::shape::screen_line(
                                "success",
                                format!("{session_id} revoked."),
                            )],
                        }),
                    )
                }
                Err(error) => {
                    let text = error.to_string();
                    audit_event(
                        data_dir,
                        state,
                        "audit.session_revoked",
                        &session_id,
                        "failed",
                        &text,
                    );
                    failure(request, text)
                }
            },
            Err(error) => failure(request, error.to_string()),
        }
    }
}
