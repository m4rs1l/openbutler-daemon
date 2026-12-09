//! `settings.set-update` pins: the update retrieval switch over the wire -
//! saved through the settings pair, reloaded into the live copy, and
//! refused before a byte is touched when the payload is not a boolean.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::temp_data_dir;
use openbutler_daemon::dispatch::{DispatchState, Host, handle};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn call(host: &Host, dir: &Path, enabled: Value) -> DaemonResponse {
    let request = DaemonRequest::new("r1", "settings.set-update").with("enabled", enabled);
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    handle(host, dir, &mut state, &request)
}

/// Reads the live switch through a call that drops the settings guard
/// before returning - holding it across a `call` would deadlock the
/// reload on this same thread.
fn live_update(host: &Host) -> Option<bool> {
    host.settings()
        .as_ref()
        .and_then(|loaded| loaded.store.update_enabled)
}

fn success_json(response: DaemonResponse) -> Value {
    let DaemonResponse::Success { result, .. } = response else {
        panic!("expected success, got {response:?}");
    };
    result
}

#[test]
fn the_switch_is_saved_and_the_live_copy_moves() {
    let dir = temp_data_dir("set-update-on");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    let answer = success_json(call(&host, &dir, json!(false)));
    assert_eq!(answer["enabled"], false);
    let text = std::fs::read_to_string(dir.join("settings.yaml")).unwrap_or_default();
    assert!(
        text.contains("updateEnabled: false"),
        "the switch lands in settings.yaml: {text}"
    );
    assert_eq!(
        live_update(&host),
        Some(false),
        "the running copy honours it without a restart"
    );

    // Back on: the background check re-reads the switch every tick.
    let answer = success_json(call(&host, &dir, json!(true)));
    assert_eq!(answer["enabled"], true);
    assert_eq!(live_update(&host), Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_non_boolean_is_refused_before_anything_is_written() {
    let dir = temp_data_dir("set-update-bad");
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    let DaemonResponse::Failure { error, .. } = call(&host, &dir, json!("on")) else {
        panic!("a string is not a switch");
    };
    assert_eq!(error, "enabled must be a boolean.");
    let text = std::fs::read_to_string(dir.join("settings.yaml")).unwrap_or_default();
    assert!(
        !text.contains("updateEnabled"),
        "a refused payload never reaches the file: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
