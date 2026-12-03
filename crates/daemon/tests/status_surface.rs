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
        "no command tone on a current client: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains(" / client ")),
        "no skew line at all when the versions match: {lines:?}"
    );
}

/// An older client hears the skew as plain information - the daemon
/// states both builds, but never commands an update from version numbers
/// alone (the catalog decides compatibility, not semver arithmetic).
#[test]
fn an_older_client_hears_the_informational_skew() {
    let dir = temp_data_dir("status-skew");
    let lines = lines_of(&status_payload(&dir, Some("0.0.12")));
    assert!(
        lines.iter().any(|line| line.contains(&format!(
            "daemon {} / client 0.0.12",
            env!("CARGO_PKG_VERSION")
        ))),
        "the older client hears both builds: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("update your client")),
        "informational, not a command: {lines:?}"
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
        "no version, no command tone: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains(" / client ")),
        "no version, no skew line: {lines:?}"
    );
}
