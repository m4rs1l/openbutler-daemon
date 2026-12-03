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

fn status_payload_with_actions(
    data_dir: &std::path::Path,
    client_version: Option<&str>,
    actions: Option<serde_json::Value>,
) -> serde_json::Value {
    let host = openbutler_daemon::dispatch::Host::new();
    let mut state = bound_state();
    let mut request = DaemonRequest::new("t-1", "status");
    if let Some(version) = client_version {
        request
            .payload
            .insert("clientVersion".to_owned(), serde_json::json!(version));
    }
    if let Some(actions) = actions {
        request.payload.insert("actions".to_owned(), actions);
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

/// The host compares the client's declared actions with its own catalog
/// and composes the advice; a full set never speaks, whatever the
/// versions are.
#[test]
fn the_host_composes_the_advice_from_the_two_catalogs() {
    let dir = temp_data_dir("status-advice");
    let all: Vec<String> = openbutler_protocol::ACTIONS
        .iter()
        .map(|action| action.name.to_owned())
        .collect();

    // Full set + an older version: no advice (the plain info line
    // already carries the versions).
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some("0.0.0"),
        Some(serde_json::json!(all.clone())),
    ));
    assert!(
        !lines.iter().any(|line| line.contains("update")),
        "a matching catalog says nothing: {lines:?}"
    );

    // One action missing + an older version: the client hears it.
    let mut behind = all.clone();
    behind.pop();
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some("0.0.0"),
        Some(serde_json::json!(behind)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "This client is out of date: update it."),
        "the host names the direction: {lines:?}"
    );

    // A newer client that still knows an action the host does not
    // declare: the host hears it.
    let mut ahead = all.clone();
    ahead.push("legacy.removed.action".to_owned());
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some("999.0.0"),
        Some(serde_json::json!(ahead)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "The host is out of date: update it."),
        "{lines:?}"
    );

    // Equal versions with a delta: neither side is newer - update both.
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some(env!("CARGO_PKG_VERSION")),
        Some(serde_json::json!(ahead)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "Client and host do not match: update both."),
        "{lines:?}"
    );

    // No versions: only the direction the catalogs prove.
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        None,
        Some(serde_json::json!(behind)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "This client is out of date: update it."),
        "{lines:?}"
    );

    // Versionless with a host-only extra: the removal case is ambiguous.
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        None,
        Some(serde_json::json!(ahead)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "Client and host do not match: update both."),
        "{lines:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A malformed list is refused before any answer: the shape is the
/// client's to keep, the judgment is the host's.
#[test]
fn a_malformed_action_list_is_refused() {
    let dir = temp_data_dir("status-actions-shape");
    let host = openbutler_daemon::dispatch::Host::new();
    let mut state = bound_state();
    let mut request = DaemonRequest::new("t-1", "status");
    request
        .payload
        .insert("actions".to_owned(), serde_json::json!("status"));
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("a malformed list must be refused, got {response:?}");
    };
    assert_eq!(error, "actions must be an array of action names.");
    let _ = std::fs::remove_dir_all(&dir);
}
