//! Response envelopes: the one place response frames are built.
//! Every door and the admission gate construct their answers here,
//! so the wire shape (version stamp, correlation id, ok flag) is
//! stated once.

use openbutler_protocol::{DAEMON_PROTOCOL_VERSION, DaemonRequest, DaemonResponse};
/// Success envelope at the current protocol version, echoing the request id.
/// Shared by the dispatcher and the admission gate: every response frame in
/// the daemon is built here.
pub(crate) fn envelope_success(id: &str, result: serde_json::Value) -> DaemonResponse {
    envelope_success_at(id, DAEMON_PROTOCOL_VERSION, result)
}

/// Success envelope at an explicit wire version: the executor door
/// negotiates its own version at hello and its replies carry that
/// stamp, never the client door's.
pub(crate) fn envelope_success_at(
    id: &str,
    version: u32,
    result: serde_json::Value,
) -> DaemonResponse {
    DaemonResponse::Success {
        version,
        id: id.to_owned(),
        ok: true,
        result,
    }
}

/// Failure envelope at the current protocol version, echoing the request id.
pub(crate) fn envelope_failure(id: &str, error: &str) -> DaemonResponse {
    envelope_failure_at(id, DAEMON_PROTOCOL_VERSION, error)
}

/// Failure envelope at an explicit wire version (see
/// [`envelope_success_at`]).
pub(crate) fn envelope_failure_at(id: &str, version: u32, error: &str) -> DaemonResponse {
    DaemonResponse::Failure {
        version,
        id: id.to_owned(),
        ok: false,
        error: error.to_owned(),
    }
}

/// Success envelope for a dispatched request.
pub(super) fn success(request: &DaemonRequest, result: serde_json::Value) -> DaemonResponse {
    envelope_success(&request.id, result)
}
/// Failure envelope for a dispatched request.
pub(super) fn failure(request: &DaemonRequest, error: String) -> DaemonResponse {
    envelope_failure(&request.id, &error)
}
