//! `executor.origins`: this account's enrolled origin machines,
//! with labels, platforms and liveness the daemon computes —
//! clients render the finished rows, never recompute them.

use std::path::Path;

use openbutler_protocol::payloads::identity::{ExecutorOriginRow, ExecutorOriginsResponse};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

use super::{DispatchState, failure, success};

pub(crate) fn list(
    data_dir: &Path,
    state: &DispatchState,
    request: &DaemonRequest,
    origin_registry: &crate::executor::OriginRegistry,
) -> DaemonResponse {
    let store = crate::store::executor_origins::ExecutorOriginStore::new(data_dir);
    match store.list_for_account(state.user()) {
        Ok(rows) => {
            let origins: Vec<ExecutorOriginRow> = rows
                .iter()
                .map(|row| ExecutorOriginRow {
                    origin_id: row.origin.clone(),
                    label: (!row.label.is_empty()).then(|| row.label.clone()),
                    platform: (!row.platform.is_empty()).then(|| row.platform.clone()),
                    live: origin_registry.get(&row.origin).is_some(),
                })
                .collect();
            let payload = serde_json::to_value(ExecutorOriginsResponse { origins })
                .unwrap_or_else(|_| json!({ "origins": [] }));
            success(request, payload)
        }
        Err(error) => failure(request, error.to_string()),
    }
}
