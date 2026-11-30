//! The catalog at the dispatch surface.
//!
//! Two promises, both pinned here: every name the protocol declares is
//! routed by the host, and the host routes no name the protocol does not
//! declare. The second is checked against the router's own source, because
//! the unknown-name gate would otherwise hide an orphan arm behind a
//! refusal instead of failing.
//!
//! The exposure boundary is pinned too: a local action never answers a
//! remote connection, with the sentence the host owns.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{ACTIONS, DaemonRequest, DaemonResponse, find};

fn request(action: &str) -> DaemonRequest {
    DaemonRequest::new("t-1", action)
}

fn failure_text(response: DaemonResponse) -> String {
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("expected a failure envelope, got {response:?}");
    };
    error
}

#[test]
fn every_catalogued_action_is_routed() {
    let data_dir = temp_data_dir("catalog");
    let host = Host::new();
    for action in ACTIONS {
        let mut state = bound_state();
        let response = dispatch::handle(&host, &data_dir, &mut state, &request(action.name));
        if let DaemonResponse::Failure { error, .. } = &response {
            assert!(
                !error.starts_with("Unknown IPC action"),
                "{} is catalogued but not routed: {error}",
                action.name
            );
        }
    }
}

#[test]
fn the_router_carries_no_action_off_the_books() {
    // Arm-position literals only: a line that starts with a quoted name and
    // reaches `=>` before its end is a match arm (alternations included).
    let source = include_str!("../src/dispatch/mod.rs");
    let mut checked = 0;
    for (number, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('"') {
            continue;
        }
        let Some(arrow) = trimmed.find("=>") else {
            continue;
        };
        let head = &trimmed[..arrow];
        for literal in head.split('"').skip(1).step_by(2) {
            assert!(
                find(literal).is_some(),
                "dispatch line {} routes {literal:?}, which the catalog does not declare",
                number + 1
            );
            checked += 1;
        }
    }
    assert!(
        checked > 50,
        "the scan must see the router's arms, saw {checked}"
    );
}

#[test]
fn a_local_action_is_refused_over_a_remote_connection() {
    let data_dir = temp_data_dir("catalog");
    let host = Host::new();
    let mut state = bound_state();
    state.set_remote(true);

    let error = failure_text(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("admin.backup"),
    ));
    assert_eq!(error, "The backup is written on the host machine only.");

    let error = failure_text(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("admin.create"),
    ));
    assert_eq!(
        error,
        "The admin account is created on the host machine only."
    );

    let error = failure_text(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.tail"),
    ));
    assert_eq!(error, "Log files are read on the host machine only.");

    let error = failure_text(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("stop"),
    ));
    assert_eq!(
        error,
        "The background host is stopped on the host machine only."
    );

    let error = failure_text(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("daemon.install"),
    ));
    assert_eq!(
        error,
        "The login entry is written on the host machine only."
    );

    let error = failure_text(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("daemon.uninstall"),
    ));
    assert_eq!(
        error,
        "The login entry is removed on the host machine only."
    );
}

#[test]
fn a_remote_action_still_answers_a_remote_connection() {
    let data_dir = temp_data_dir("catalog");
    let host = Host::new();
    let mut state = bound_state();
    state.set_remote(true);

    // Not the local refusal: whatever the action makes of the empty payload,
    // the exposure gate let it through.
    let response = dispatch::handle(&host, &data_dir, &mut state, &request("session.search"));
    let text = match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { .. } => String::new(),
    };
    assert!(
        !text.contains("host machine only"),
        "session.search is a remote action, got: {text}"
    );
}

#[test]
fn a_name_outside_the_catalog_is_refused_before_binding() {
    let data_dir = temp_data_dir("catalog");
    let host = Host::new();
    // Unbound on purpose: without the catalog gate the binding gate would
    // answer first, so this asserts the gate's place in the order.
    let mut state = DispatchState::new();
    let error = failure_text(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("team.manage"),
    ));
    assert_eq!(error, "Unknown IPC action: team.manage");
}
