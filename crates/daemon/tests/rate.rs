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
