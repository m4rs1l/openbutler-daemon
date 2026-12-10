//! The observability family's adoption at the wire: refusals still
//! flow through `handle()` byte for byte after the arms switched to
//! `request.parse()`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{signed_in_state, temp_data_dir};
use openbutler_daemon::dispatch::{self, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};

fn refusal(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

#[test]
fn observability_sentences_survive_typed_parsing() {
    let dir = temp_data_dir("payload-observability");
    let host = Host::new();
    let mut state = signed_in_state();

    // events.retry: the id gate answers before anything else.
    let request = DaemonRequest::new("e-1", "events.retry");
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "eventId must be a non-empty string under 64 bytes.");

    // audit.query: the limit gate, whole-number semantics.
    let request = DaemonRequest::new("a-1", "audit.query").with("limit", serde_json::json!(0));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "limit must be a whole number between 1 and 1000.");

    // usage.report: the days window.
    let request = DaemonRequest::new("u-1", "usage.report").with("days", serde_json::json!(9999));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(error, "days must be a whole number between 1 and 3650.");

    let _ = std::fs::remove_dir_all(&dir);
}
