//! `sandbox.network` pins: the per-account egress mode and
//! allowlist, the own-account rule, and the seeded defaults.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

mod common;

use common::temp_data_dir;
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_daemon::settings::sandbox::{SandboxNetworkMode, load_account_sandbox};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn seed_admin(dir: &Path, username: &str) -> String {
    UserStore::new(dir)
        .create(username, "correct horse battery")
        .expect("seed admin")
        .id
}

fn seed_member(dir: &Path, username: &str) -> String {
    UserStore::new(dir)
        .add(username, "correct horse battery", "member")
        .expect("seed member")
        .id
}

/// A signed-in member connection: remote door, own account id,
/// the ordinary member keys (sessions.write included).
fn member_state(account_id: &str) -> DispatchState {
    let mut state = DispatchState::new();
    state.set_actor("ses-member-test");
    state.set_remote(true);
    state.set_user(account_id);
    state.set_role("member");
    state.set_capabilities(
        ["self", "sessions.write", "sessions.read", "status.read"]
            .iter()
            .map(|key| (*key).to_owned()),
    );
    state
}

fn call_as(host: &Host, dir: &Path, state: &mut DispatchState, payload: Value) -> DaemonResponse {
    let mut request = DaemonRequest::new("r1", "sandbox.network");
    if let Value::Object(fields) = payload {
        for (key, value) in fields {
            request.payload.insert(key, value);
        }
    }
    dispatch::handle(host, dir, state, &request)
}

fn ok(host: &Host, dir: &Path, state: &mut DispatchState, payload: Value) -> Value {
    match call_as(host, dir, state, payload) {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got {error}"),
    }
}

fn refusal(host: &Host, dir: &Path, state: &mut DispatchState, payload: Value) -> String {
    match call_as(host, dir, state, payload) {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got {result}"),
    }
}

#[test]
fn a_machine_get_shows_the_seeded_default_state() {
    let dir = temp_data_dir("sandbox-net-default");
    let _alice = seed_admin(&dir, "alice");
    let host = Host::new();
    let mut machine = DispatchState::new();
    machine.trust_machine_identity();

    let result = ok(
        &host,
        &dir,
        &mut machine,
        json!({ "command": "get", "account": "alice" }),
    );
    assert_eq!(result["network"], "restricted");
    assert!(
        result["allowlist"].as_array().expect("allowlist").len() >= 200,
        "the seeded allowlist is broad"
    );
    assert!(
        result["sentence"]
            .as_str()
            .expect("sentence")
            .contains("restricted"),
        "{result}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_member_manages_only_their_own_sandbox() {
    let dir = temp_data_dir("sandbox-net-own");
    let _alice = seed_admin(&dir, "alice");
    let bob = seed_member(&dir, "bob");
    let host = Host::new();
    let mut member = member_state(&bob);

    let result = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "set", "network": "restricted" }),
    );
    assert_eq!(result["network"], "restricted");
    assert_eq!(
        load_account_sandbox(&dir, &bob, &openbutler_daemon::logging::Logger::discarded())
            .expect("state")
            .network,
        SandboxNetworkMode::Restricted
    );

    let refused = refusal(
        &host,
        &dir,
        &mut member,
        json!({ "command": "set", "network": "open", "account": "alice" }),
    );
    assert!(refused.contains("another account's sandbox"), "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_machine_set_without_an_account_refuses() {
    let dir = temp_data_dir("sandbox-net-machine");
    let _alice = seed_admin(&dir, "alice");
    let host = Host::new();
    let mut machine = DispatchState::new();
    machine.trust_machine_identity();

    let refused = refusal(
        &host,
        &dir,
        &mut machine,
        json!({ "command": "set", "network": "open" }),
    );
    assert!(refused.contains("account is required"), "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn allowlist_edits_round_trip_and_refuse_honestly() {
    let dir = temp_data_dir("sandbox-net-allow");
    let _alice = seed_admin(&dir, "alice");
    let bob = seed_member(&dir, "bob");
    let host = Host::new();
    let mut member = member_state(&bob);

    let added = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "allow", "domain": "Example.COM" }),
    );
    assert!(
        added["sentence"]
            .as_str()
            .expect("sentence")
            .contains("Allowed example.com"),
        "{added}"
    );
    let again = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "allow", "domain": "example.com" }),
    );
    assert!(
        again["sentence"]
            .as_str()
            .expect("sentence")
            .contains("already allowed"),
        "{again}"
    );

    let removed = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "remove", "domain": "example.com" }),
    );
    assert!(
        removed["sentence"]
            .as_str()
            .expect("sentence")
            .contains("Removed example.com"),
        "{removed}"
    );
    let absent = ok(
        &host,
        &dir,
        &mut member,
        json!({ "command": "remove", "domain": "example.com" }),
    );
    assert!(
        absent["sentence"]
            .as_str()
            .expect("sentence")
            .contains("not on"),
        "{absent}"
    );

    let bad_domain = refusal(
        &host,
        &dir,
        &mut member,
        json!({ "command": "allow", "domain": "not a domain!" }),
    );
    assert!(bad_domain.contains("domain name"), "{bad_domain}");

    let bad_mode = refusal(
        &host,
        &dir,
        &mut member,
        json!({ "command": "set", "network": "wide-open" }),
    );
    assert!(bad_mode.contains("off, restricted, or open"), "{bad_mode}");
    let _ = std::fs::remove_dir_all(&dir);
}
