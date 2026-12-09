//! The per-connection pace at the dispatch surface: the burst spends,
//! then the host refuses with its own sentence — through the same
//! dispatch point, so the refusal is counted in `/metrics` like any
//! other failure.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::dispatch::rate::RATE_BURST;
use openbutler_daemon::dispatch::{self, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};

#[test]
fn a_connection_that_outpaces_the_host_is_refused_with_its_sentence() {
    let dir = temp_data_dir("rate");
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();

    for round in 0..RATE_BURST as usize {
        let response = dispatch::handle(
            &host,
            &dir,
            &mut state,
            &DaemonRequest::new(format!("burst-{round}"), "status"),
        );
        assert!(
            matches!(response, DaemonResponse::Success { .. }),
            "the burst is served: {response:?}"
        );
    }

    let response = dispatch::handle(
        &host,
        &dir,
        &mut state,
        &DaemonRequest::new("over", "status"),
    );
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("the pace must refuse, got {response:?}");
    };
    assert_eq!(error, "Too many requests. Retry shortly.");

    // The refusal is counted under the action it refused: the metrics
    // registry sees every answer the dispatcher gives.
    let failures = host.metrics().count("status", "failure");
    assert_eq!(failures, 1, "the refusal reaches the registry");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The session's pace is bigger than any one connection: a flood of
/// short-lived connections (one-shot commands, parallel windows) spends one
/// shared budget, and a fresh connection from the same session still hears
/// the refusal while another session is unaffected.
#[test]
fn one_sessions_connections_share_a_pace() {
    use openbutler_daemon::dispatch::rate::SESSION_RATE_BURST;

    let dir = temp_data_dir("rate-session");
    let host = Host::new();

    // Spend the shared budget across several fresh connections, each of
    // which has a full per-connection bucket of its own.
    let budget = SESSION_RATE_BURST as usize;
    let mut served = 0usize;
    let mut session_refused = false;
    for connection in 0..((budget / 30) + 3) {
        let mut state = bound_state();
        state.trust_machine_identity();
        state.set_actor("dev-SESSION1");
        for round in 0..30 {
            let response = dispatch::handle(
                &host,
                &dir,
                &mut state,
                &DaemonRequest::new(format!("s-{connection}-{round}"), "status"),
            );
            match response {
                DaemonResponse::Success { .. } => served += 1,
                DaemonResponse::Failure { error, .. } => {
                    assert_eq!(error, "Too many requests. Retry shortly.");
                    session_refused = true;
                    break;
                }
            }
        }
        if session_refused {
            break;
        }
    }
    assert!(
        session_refused,
        "the session budget must run out after {served} served requests"
    );

    // A fresh connection from the same session is still refused...
    let mut same = bound_state();
    same.trust_machine_identity();
    same.set_actor("dev-SESSION1");
    let response = dispatch::handle(
        &host,
        &dir,
        &mut same,
        &DaemonRequest::new("same-again", "status"),
    );
    assert!(
        matches!(response, DaemonResponse::Failure { .. }),
        "a fresh connection of the same session shares the budget: {response:?}"
    );

    // ...while another session is untouched.
    let mut other = bound_state();
    other.trust_machine_identity();
    other.set_actor("dev-SESSION2");
    let response = dispatch::handle(
        &host,
        &dir,
        &mut other,
        &DaemonRequest::new("other-session", "status"),
    );
    assert!(
        matches!(response, DaemonResponse::Success { .. }),
        "another session keeps its own budget: {response:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
