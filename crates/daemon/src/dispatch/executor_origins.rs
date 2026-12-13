//! `executor.origins`: this account's enrolled origin machines,
//! with labels, platforms and liveness the daemon computes —
//! clients render the finished rows, never recompute them.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

use super::{DispatchState, failure, success};

pub(crate) fn list(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
) -> DaemonResponse {
    let store = crate::store::executor_origins::ExecutorOriginStore::new(data_dir);
    match store.list_for_account(state.user()) {
        Ok(rows) => {
            let origins: Vec<serde_json::Value> = rows
                .iter()
                .map(|row| {
                    json!({
                        "originId": row.origin,
                        "label": row.label,
                        "platform": row.platform,
                        "live": crate::executor::registry().get(&row.origin).is_some(),
                    })
                })
                .collect();
            success(request, json!({ "origins": origins }))
        }
        Err(error) => failure(request, error.to_string()),
    }
}
