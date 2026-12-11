//! `audit.query`: append-only evidence the host verifies as it reads it.

use std::path::Path;

use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

use super::super::{failure, success};

/// `audit.query`: `{limit?, event?, actor?, result?, since?, until?,
/// order?}` → `{records: [...]}`, newest first by default (`order:
/// "oldest"` walks the chain the other way), the newest matching
/// records the chain carries.
pub(crate) fn query(data_dir: &Path, request: &DaemonRequest) -> DaemonResponse {
    match query_records(data_dir, request) {
        Ok(records) => success(request, json!({ "records": records })),
        Err(error) => failure(request, error),
    }
}

fn query_records(
    data_dir: &Path,
    request: &DaemonRequest,
) -> Result<Vec<serde_json::Value>, String> {
    let payload: openbutler_protocol::payloads::observability::AuditQueryPayload =
        request.parse().map_err(|error| error.to_string())?;
    let limit = payload.limit;
    let event = payload.event;
    let actor = payload.actor;
    let result = payload.result;
    let since = optional_stamp(request, "since")?;
    let until = optional_stamp(request, "until")?;
    let oldest = match request.get("order") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) if text == "oldest" => true,
        Some(Value::String(text)) if text == "newest" => false,
        Some(_) => return Err("order must be newest or oldest.".to_owned()),
    };
    let mut records = crate::audit::query(
        data_dir,
        &crate::audit::Filters {
            limit: limit as usize,
            event: event.as_deref(),
            actor: actor.as_deref(),
            result: result.as_deref(),
            since,
            until,
        },
    );
    // The chain reads oldest-first; the answer presents newest-first
    // unless the caller asked for the other end.
    if !oldest {
        records.reverse();
    }
    Ok(records)
}

/// One optional RFC 3339 boundary.
fn optional_stamp(
    request: &DaemonRequest,
    name: &str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    match request.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => chrono::DateTime::parse_from_rfc3339(text)
            .map(|stamp| Some(stamp.with_timezone(&chrono::Utc)))
            .map_err(|_| format!("{name} must be an RFC 3339 timestamp.")),
        Some(_) => Err(format!("{name} must be an RFC 3339 timestamp.")),
    }
}
