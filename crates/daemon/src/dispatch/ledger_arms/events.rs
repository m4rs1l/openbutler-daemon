//! `ledger.events`, `ledger.actions`, `events.retry`.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use serde_json::json;

use super::super::{failure, success};
use crate::ledger;

pub(crate) fn events(
    data_dir: &Path,
    request: &DaemonRequest,
) -> openbutler_protocol::DaemonResponse {
    let payload: openbutler_protocol::payloads::observability::LedgerEventsPayload =
        match request.parse() {
            Ok(payload) => payload,
            Err(error) => return failure(request, error.to_string()),
        };
    match ledger::list_events(data_dir, payload.limit.as_ref()) {
        Ok(rows) => success(
            request,
            serde_json::to_value(rows).unwrap_or_else(|_| json!([])),
        ),
        Err(error) => failure(request, error.to_string()),
    }
}

pub(crate) fn actions(
    data_dir: &Path,
    request: &DaemonRequest,
) -> openbutler_protocol::DaemonResponse {
    let payload: openbutler_protocol::payloads::observability::LedgerActionsPayload =
        match request.parse() {
            Ok(payload) => payload,
            Err(error) => return failure(request, error.to_string()),
        };
    match ledger::list_actions(data_dir, payload.limit.as_ref()) {
        Ok(rows) => success(
            request,
            serde_json::to_value(rows).unwrap_or_else(|_| json!([])),
        ),
        Err(error) => failure(request, error.to_string()),
    }
}

pub(crate) fn retry(
    data_dir: &Path,
    request: &DaemonRequest,
) -> openbutler_protocol::DaemonResponse {
    let payload: openbutler_protocol::payloads::observability::EventsRetryPayload =
        match request.parse() {
            Ok(payload) => payload,
            Err(error) => return failure(request, error.to_string()),
        };
    match ledger::retry_event(data_dir, &payload.event_id) {
        Ok(queued) => success(request, json!({ "queued": queued })),
        Err(error) => failure(request, error.to_string()),
    }
}
