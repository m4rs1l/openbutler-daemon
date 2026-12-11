//! `workspace.acknowledge-root`: the informed-root warning's ack.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

use super::super::{DispatchState, audit_event, failure, success};

pub(crate) fn acknowledge_root(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    // The workspace id is the FRAME id: the envelope consumes
    // `id`, so a payload copy can never arrive on the wire
    // (live testing: the payload parse always read "" and every
    // ack failed with "no such workspace"). Same
    // target-in-frame-id pattern as `job.cancel`.
    let id = request.id.clone();
    let result = crate::WorkspaceStore::new(data_dir)
        .acknowledge_root_warning(&id, state.user(), crate::auth::now_ms() as i64)
        .map(|()| json!({ "id": id }))
        .map_err(|error| error.to_string());
    match result {
        Ok(payload) => {
            audit_event(
                data_dir,
                state,
                "audit.root_warning_ack",
                payload["id"].as_str().unwrap_or(""),
                "ok",
                "",
            );
            success(request, payload)
        }
        Err(error) => {
            audit_event(
                data_dir,
                state,
                "audit.root_warning_ack",
                &id,
                "failed",
                &error,
            );
            failure(request, error)
        }
    }
}
