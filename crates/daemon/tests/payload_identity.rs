//! The identity/admin family's adoption at the wire: refusals still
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

/// Pre-attach actions need no binding; the account gate needs keys,
/// which `signed_in_state` grants (ALL capabilities).
#[test]
fn user_add_and_keys_add_sentences_survive_typed_parsing() {
    let dir = temp_data_dir("payload-user-keys");
    let host = Host::new();
    let mut state = signed_in_state();

    let request = DaemonRequest::new("u-1", "user.add");
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(
        error,
        "username must be a non-empty string under 256 bytes."
    );

    let request = DaemonRequest::new("k-1", "keys.add");
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(
        error,
        "provider must be a non-empty string under 128 bytes."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `sessions.prune` is local-exposure: the pipe-side connection (not
/// remote) reaches it, and its duration grammar answers first.
#[test]
fn prune_duration_sentence_survives_typed_parsing() {
    let dir = temp_data_dir("payload-prune");
    let host = Host::new();
    let mut state = signed_in_state();

    let request = DaemonRequest::new("p-1", "sessions.prune")
        .with("olderThan", serde_json::json!("nonsense"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(
        error,
        "Invalid duration \"nonsense\". Use a value like 30d, 12h, 90m, or 2w."
    );

    let _ = std::fs::remove_dir_all(&dir);
}
