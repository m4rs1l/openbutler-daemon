//! `auth.logout`: revoke this connection's device session.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

use super::super::{DispatchState, audit_event, failure, success};

pub(crate) fn logout(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // A session exists wherever admission minted one: the remote
    // socket and, since the pipe admits a `login` opening frame,
    // this door too. Without a sign-in there is nothing to revoke.
    if !state.has_session() {
        failure(
            request,
            "This connection has no session to sign out.".to_owned(),
        )
    } else {
        let actor = state.actor().to_owned();
        match crate::auth::SessionStore::new(data_dir).revoke(&actor, crate::auth::now_ms()) {
            Ok(revoked) => {
                let sentence = if revoked {
                    "Signed out; this device's session is revoked.".to_owned()
                } else {
                    "Signed out; this device's session was already gone.".to_owned()
                };
                audit_event(data_dir, state, "audit.session_revoked", &actor, "ok", "");
                success(
                    request,
                    json!({
                        "revoked": revoked,
                        "lines": [crate::shape::screen_line("success", sentence)],
                    }),
                )
            }
            Err(error) => {
                let text = error.to_string();
                audit_event(
                    data_dir,
                    state,
                    "audit.session_revoked",
                    &actor,
                    "failed",
                    &text,
                );
                failure(request, text)
            }
        }
    }
}
