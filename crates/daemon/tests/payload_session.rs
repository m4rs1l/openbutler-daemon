//! The session-family adoption at the wire: refusals still flow
//! through `handle()` byte for byte after the arms switched to
//! `request.parse()`, and the daemon's paging constants agree with the
//! protocol's wire constants (one number on both sides).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{signed_in_state, temp_data_dir, with_binding};
use openbutler_daemon::dispatch::{self, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};

fn refusal(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

/// A signed-in, bound connection: the account gate answers before any
/// payload parses, so the pins start past it.
fn signed_in_bound() -> openbutler_daemon::dispatch::DispatchState {
    let mut state = signed_in_state();
    state.binding_key = Some("sdk-phase0-test-key".to_owned());
    state
}

/// The paging numbers exist twice — the protocol validates the wire,
/// the daemon pages the index — and this pins them to one value.
#[test]
fn protocol_and_daemon_search_limits_agree() {
    assert_eq!(
        openbutler_protocol::payloads::session::SEARCH_LIMIT_MAX,
        openbutler_daemon::indexing::MAX_LIMIT as u64
    );
    assert_eq!(
        openbutler_protocol::payloads::session::SEARCH_LIMIT_DEFAULT,
        openbutler_daemon::indexing::DEFAULT_LIMIT
    );
    assert_eq!(
        openbutler_protocol::payloads::session::WORKSPACE_ROOT_MAX_BYTES,
        openbutler_daemon::dispatch::MAX_WORKSPACE_PATH_BYTES
    );
}

#[test]
fn session_search_sentences_survive_typed_parsing() {
    let dir = temp_data_dir("payload-search");
    let host = Host::new();
    let mut state = signed_in_bound();

    let request = with_binding(&state, DaemonRequest::new("s-1", "session.search"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "query must be a non-empty string under 500 bytes.");

    let request = with_binding(
        &state,
        DaemonRequest::new("s-2", "session.search")
            .with("query", serde_json::json!("q"))
            .with("limit", serde_json::json!(0)),
    );
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "limit must be an integer between 1 and 50.");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_queue_and_approve_sentences_survive_typed_parsing() {
    let dir = temp_data_dir("payload-queue-approve");
    let host = Host::new();
    let mut state = signed_in_bound();

    let request = with_binding(&state, DaemonRequest::new("q-1", "session.queue"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(
        error,
        "sessionId must be a non-empty string under 64 bytes."
    );

    let request = with_binding(&state, DaemonRequest::new("q-2", "session.approve"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "Approval decision must be allow, deny, or always.");

    let _ = std::fs::remove_dir_all(&dir);
}
