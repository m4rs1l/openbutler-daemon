//! Typed payload adoption keeps two invariants pinned at the wire:
//! the exact `require_*` refusal sentences still flow through `handle()`
//! after the switch to `request.parse()`, and the envelope's
//! connection-level keys (`clientName` / `clientVersion`) plus unknown
//! keys still ride an adopted arm into the roster.
//!
//! These are characterization pins for a wire-identical refactor: they
//! pass before and after adoption by design — that equality is the
//! invariant. Mutation-checked once at adoption (see the ledger).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{signed_in_state, temp_data_dir};
use openbutler_daemon::dispatch::clients::Door;
use openbutler_daemon::dispatch::fanout::{EventSink, SharedSink};
use openbutler_daemon::dispatch::{self, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};

/// A sink that accepts every frame: roster filler for the identify pin.
#[derive(Default)]
struct QuietSink;

impl EventSink for QuietSink {
    fn try_send(&self, _frame: Vec<u8>) -> bool {
        true
    }
}

fn quiet_sink() -> SharedSink {
    std::sync::Arc::new(QuietSink)
}

fn refusal(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

/// The account gate answers before the payload parses, so this sentence
/// must survive the typed switch byte for byte.
#[test]
fn device_revoke_missing_session_sentence_survives_typed_parsing() {
    let dir = temp_data_dir("payload-revoke-sentence");
    let host = Host::new();
    let mut state = signed_in_state();
    let request = DaemonRequest::new("r-1", "device.revoke");
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request));
    assert_eq!(
        error,
        "sessionId must be a non-empty string under 64 bytes."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An adopted arm still lets the envelope's connection-level keys and
/// any unknown key through: `handle()` records the client pair before
/// routing, and the typed payload ignores what it does not declare.
#[test]
fn adopted_arm_keeps_client_pair_and_unknown_keys_working() {
    let dir = temp_data_dir("payload-identify");
    let host = Host::new();
    let connection = host.clients().register(quiet_sink(), Door::Tcp);
    let mut state = signed_in_state();
    state.set_roster_id(connection);

    let mut request = DaemonRequest::new("r-2", "device.list");
    request
        .payload
        .insert("clientName".to_owned(), serde_json::json!("web"));
    request
        .payload
        .insert("clientVersion".to_owned(), serde_json::json!("9.9"));
    request
        .payload
        .insert("unknownKey".to_owned(), serde_json::json!(1));

    let response = dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Success { .. } = response else {
        panic!("device.list must answer, got {response:?}");
    };

    let entry = host
        .clients()
        .attachment(connection)
        .expect("the entry exists");
    assert_eq!(entry.client, "web");
    assert_eq!(entry.version, "9.9");

    let _ = std::fs::remove_dir_all(&dir);
}
