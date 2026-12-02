//! The status surface at the wire: the acting account's keys and the
//! version skew ride in the host's own answer, because the host computes
//! what a client may show - never the client.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_protocol::{DaemonRequest, DaemonResponse};

mod common;

use common::{bound_state, temp_data_dir};

fn status_payload(data_dir: &std::path::Path, client_version: Option<&str>) -> serde_json::Value {
    let host = openbutler_daemon::dispatch::Host::new();
    let mut state = bound_state();
    let mut request = DaemonRequest::new("t-1", "status");
    if let Some(version) = client_version {
        request
            .payload
            .insert("clientVersion".to_owned(), serde_json::json!(version));
    }
    let response = openbutler_daemon::dispatch::handle(&host, data_dir, &mut state, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    result
}

fn lines_of(payload: &serde_json::Value) -> Vec<String> {
    payload["lines"]
        .as_array()
        .expect("status carries lines")
        .iter()
        .map(|line| line["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// A current client hears no skew; the keys still travel.
#[test]
fn a_current_client_sees_no_skew_but_the_keys() {
    let dir = temp_data_dir("status-current");
    let lines = lines_of(&status_payload(&dir, Some(env!("CARGO_PKG_VERSION"))));
    assert!(
        lines.iter().any(|line| line.contains("capabilities:")),
        "the account's keys are rendered: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("update your client")),
        "a current client hears no skew: {lines:?}"
    );
}

/// An older client hears the skew sentence - the daemon computes it from
/// its own build and the version the client states.
#[test]
fn an_older_client_hears_the_skew_sentence() {
    let dir = temp_data_dir("status-skew");
    let lines = lines_of(&status_payload(&dir, Some("0.0.12")));
    assert!(
        lines.iter().any(|line| line.contains("update your client")),
        "the older client hears the skew: {lines:?}"
    );
}

/// A legacy client that states no version hears nothing extra (the wire
/// shape stays additive).
#[test]
fn a_client_that_states_no_version_hears_nothing_extra() {
    let dir = temp_data_dir("status-legacy");
    let lines = lines_of(&status_payload(&dir, None));
    assert!(
        !lines.iter().any(|line| line.contains("update your client")),
        "no version, no skew: {lines:?}"
    );
}
