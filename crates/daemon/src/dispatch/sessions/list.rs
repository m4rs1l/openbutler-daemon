//! `session.list`: the picker, scoped to the acting account.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse, SessionListAnswer};
use serde_json::json;

use super::super::{DispatchState, failure, owned_session_ids, success};
use super::lines::session_list_lines;
use crate::state::{self, WorkspaceFilter};

pub(crate) fn list(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
    logger: &crate::logging::Logger,
) -> DaemonResponse {
    let filter = match state.binding_key.as_deref() {
        Some(key) => WorkspaceFilter::Exactly(key.to_owned()),
        None => WorkspaceFilter::Any,
    };
    match state::list_sessions(data_dir, &filter, logger) {
        Ok(mut sessions) => {
            // Ownership scope on the picker: a member sees the
            // rows it owns (and nobody's unowned ones).
            if let Some(ids) = owned_session_ids(data_dir, state) {
                sessions.retain(|session| ids.contains(&session.id));
            }
            // The picker screen, composed here: one line per row,
            // or the empty sentence. A client prints it.
            let lines = session_list_lines(&sessions);
            success(
                request,
                serde_json::to_value(SessionListAnswer { sessions, lines })
                    .unwrap_or_else(|_| json!({ "sessions": [], "lines": [] })),
            )
        }
        Err(error) => failure(request, error.to_string()),
    }
}
