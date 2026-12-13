//! `keys.list` / `keys.add` / `keys.remove` pins: the store semantics from
//! `cli/keys.ts` (read 2026-11-26) — append without duplicates, drop
//! keeping the entry, display tails only, the classification refusals and
//! the local-only write gate — plus the split that puts keys in
//! config.yaml and never in settings.yaml.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::temp_data_dir;
use openbutler_daemon::dispatch::{DispatchState, Host, handle};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn call(host: &Host, dir: &Path, action: &str, payload: Value) -> DaemonResponse {
    let mut request = DaemonRequest::new("r1", action);
    if let Value::Object(fields) = payload {
        request.payload = fields;
    }
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    handle(host, dir, &mut state, &request)
}

fn result_of(response: DaemonResponse) -> Value {
    let DaemonResponse::Success { result, .. } = response else {
        panic!("expected success, got {response:?}");
    };
    result
}

fn error_of(response: DaemonResponse) -> String {
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("expected a refusal, got {response:?}");
    };
    error
}

fn host_over(dir: &Path) -> Host {
    // The file document is this suite's backend (as in CI): the
    // native store is machine-global, so parallel tests sharing a
    // provider id would collide in the OS keyring.
    openbutler_daemon::keys::force_backend_for_tests(openbutler_daemon::keys::BackendKind::File);
    let host = Host::new();
    host.reload_settings(dir).expect("settings load");
    host
}

/// A settings file with one configured provider and one MCP server
/// (in a per-account file, where definitions live now).
fn seed(dir: &Path) {
    std::fs::write(
        dir.join("settings.yaml"),
        "providers:\n  mock:\n    enabled: true\n    keys: []\n",
    )
    .unwrap();
    let mcp_dir = dir.join("accounts").join("usr-seed");
    std::fs::create_dir_all(&mcp_dir).unwrap();
    std::fs::write(
        mcp_dir.join("mcp.yaml"),
        "local:\n  transport: stdio\n  command: npx\n",
    )
    .unwrap();
}

#[test]
fn list_without_providers_answers_an_empty_row_set() {
    let dir = temp_data_dir("keys-empty");
    let host = host_over(&dir);
    let result = result_of(call(&host, &dir, "keys.list", json!({})));
    assert_eq!(result["providers"], json!([]));
}

#[test]
fn add_creates_the_entry_persists_and_shows_only_tails() {
    let dir = temp_data_dir("keys-add");
    // The source refuses unknown providers: the entry exists (empty) or
    // the catalog knows the id.
    std::fs::write(
        dir.join("settings.yaml"),
        "providers:\n  acme:\n    enabled: true\n    keys: []\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let result = result_of(call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "acme", "keys": ["  sk-first  ", "sk-second", "sk-first"] }),
    ));
    assert_eq!(result["added"], json!(2));

    let listed = result_of(call(&host, &dir, "keys.list", json!({})));
    let row = &listed["providers"][0];
    assert_eq!(row["id"], "acme");
    assert_eq!(row["enabled"], json!(true));
    assert_eq!(row["keyCount"], json!(2));
    // Display fragments, never the key.
    assert_eq!(row["tails"], json!(["…irst", "…cond"]));
    assert!(!listed.to_string().contains("sk-first"));
}

#[test]
fn add_to_an_existing_provider_appends_without_duplicates() {
    let dir = temp_data_dir("keys-append");
    seed(&dir);
    let host = host_over(&dir);
    assert_eq!(
        result_of(call(
            &host,
            &dir,
            "keys.add",
            json!({ "provider": "mock", "keys": ["sk-one"] }),
        ))["added"],
        json!(1)
    );
    // The same key again is not new; a fresh one is.
    assert_eq!(
        result_of(call(
            &host,
            &dir,
            "keys.add",
            json!({ "provider": "mock", "keys": ["sk-one", "sk-two"] }),
        ))["added"],
        json!(1)
    );
    let listed = result_of(call(&host, &dir, "keys.list", json!({})));
    assert_eq!(listed["providers"][0]["keyCount"], json!(2));
}

#[test]
fn adding_a_key_that_is_already_stored_says_so() {
    let dir = temp_data_dir("keys-duplicate");
    seed(&dir);
    let host = host_over(&dir);
    let first = result_of(call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "mock", "keys": ["sk-one"] }),
    ));
    assert_eq!(first["added"], json!(1));

    // The same key again stores nothing new - and the line must say
    // THAT: "0 keys saved" reads like a failure when the store holds
    // the key perfectly well (the live-test finding).
    let again = result_of(call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "mock", "keys": ["sk-one"] }),
    ));
    assert_eq!(again["added"], json!(0));
    let lines = again["lines"].as_array().expect("lines");
    let text = lines[0]["text"].as_str().expect("the line");
    assert!(
        text.contains("already stored"),
        "a duplicate says it is already stored: {text}"
    );
    assert!(
        !text.contains("0 keys"),
        "never the misleading zero count: {text}"
    );
}

#[test]
fn remove_clears_the_keys_and_keeps_the_entry() {
    let dir = temp_data_dir("keys-remove");
    std::fs::write(
        dir.join("settings.yaml"),
        "providers:\n  acme:\n    enabled: true\n    keys: []\n",
    )
    .unwrap();
    let host = host_over(&dir);
    call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "acme", "keys": ["sk-a", "sk-b"] }),
    );
    let result = result_of(call(
        &host,
        &dir,
        "keys.remove",
        json!({ "provider": "acme" }),
    ));
    assert_eq!(result["removed"], json!(2));
    let listed = result_of(call(&host, &dir, "keys.list", json!({})));
    assert_eq!(listed["providers"][0]["id"], "acme");
    assert_eq!(listed["providers"][0]["keyCount"], json!(0));
    // Nothing left to drop on a second call.
    assert_eq!(
        result_of(call(
            &host,
            &dir,
            "keys.remove",
            json!({ "provider": "acme" }),
        ))["removed"],
        json!(0)
    );
}

#[test]
fn an_mcp_server_id_is_refused_with_the_source_sentence() {
    let dir = temp_data_dir("keys-mcp");
    seed(&dir);
    let host = host_over(&dir);
    let error = error_of(call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "local", "keys": ["sk-x"] }),
    ));
    assert!(error.starts_with("\"local\" is an MCP server, not a model provider."));
    assert!(error.contains("openbutler mcp"));
}

#[test]
fn an_unknown_provider_is_refused_with_the_source_sentence() {
    let dir = temp_data_dir("keys-unknown");
    seed(&dir);
    let host = host_over(&dir);
    let error = error_of(call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "nope", "keys": ["sk-x"] }),
    ));
    assert_eq!(
        error,
        "Unknown provider \"nope\". Add it first with: openbutler providers add nope."
    );
}

#[test]
fn keys_must_be_an_array_of_strings() {
    let dir = temp_data_dir("keys-shape");
    seed(&dir);
    let host = host_over(&dir);
    for payload in [
        json!({ "provider": "mock" }),
        json!({ "provider": "mock", "keys": "sk-x" }),
        json!({ "provider": "mock", "keys": [7] }),
    ] {
        let error = error_of(call(&host, &dir, "keys.add", payload.clone()));
        assert_eq!(error, "keys must be an array of strings.", "{payload}");
    }
}

#[test]
fn a_signed_in_remote_session_may_write_the_store() {
    let dir = temp_data_dir("keys-remote");
    seed(&dir);
    let host = host_over(&dir);
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    common::admit_as_admin(&mut state);
    let mut request = DaemonRequest::new("r1", "keys.add");
    request.payload.insert("provider".to_owned(), json!("mock"));
    request
        .payload
        .insert("keys".to_owned(), json!(["sk-remote"]));
    // A remote connection only exists after the admin signed in, so this write
    // is the admin's own; the local-only rule covers identity and process
    // control, not the provider store.
    let response = handle(&host, &dir, &mut state, &request);
    assert!(
        !matches!(response, DaemonResponse::Failure { .. }),
        "{response:?}"
    );
    let secrets = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
    assert!(secrets.contains("sk-remote"), "{secrets}");
}

#[test]
fn keys_land_in_config_yaml_and_never_in_settings_yaml() {
    let dir = temp_data_dir("keys-split");
    std::fs::write(
        dir.join("settings.yaml"),
        "providers:\n  acme:\n    enabled: true\n    keys: []\n",
    )
    .unwrap();
    let host = host_over(&dir);
    call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "acme", "keys": ["sk-super-secret-value"] }),
    );
    let settings = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(
        !settings.contains("sk-super-secret-value"),
        "settings.yaml must never carry a key: {settings}"
    );
    let secrets = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
    assert!(
        secrets.contains("sk-super-secret-value"),
        "config.yaml is the key store: {secrets}"
    );
}

#[test]
fn add_lands_in_the_store_and_clears_the_file_entry() {
    let dir = temp_data_dir("keys-store-add");
    std::fs::write(
        dir.join("settings.yaml"),
        "providers:\n  acme:\n    enabled: true\n    keys: []\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let result = result_of(call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "acme", "keys": ["sk-landed"] }),
    ));
    assert_eq!(result["added"], json!(1));

    // The value lives behind the backend trait: whatever backend this
    // process selected, the store is the source.
    let backend = openbutler_daemon::keys::backend(&dir);
    assert_eq!(
        backend
            .get(&openbutler_daemon::keys::account::provider_key("acme", 0))
            .unwrap(),
        Some("sk-landed".to_owned()),
        "the store is the source"
    );

    // The roster travels in the public settings.
    let settings = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(
        settings.contains("keySlots"),
        "the roster persists: {settings}"
    );
}

#[test]
fn a_fresh_host_reload_still_shows_the_tails() {
    let dir = temp_data_dir("keys-reload-tails");
    std::fs::write(
        dir.join("settings.yaml"),
        "providers:\n  acme:\n    enabled: true\n    keys: []\n",
    )
    .unwrap();
    let host = host_over(&dir);
    result_of(call(
        &host,
        &dir,
        "keys.add",
        json!({ "provider": "acme", "keys": ["sk-reloaded"] }),
    ));

    // A brand-new host over the same directory: the hydration must
    // pull the value from the store, not from a file.
    let fresh = host_over(&dir);
    let listed = result_of(call(&fresh, &dir, "keys.list", json!({})));
    let row = &listed["providers"][0];
    assert_eq!(row["keyCount"], json!(1));
    let tails = row["tails"].as_array().expect("tails");
    assert_eq!(tails.len(), 1, "one display fragment per key");
    let fragment = tails[0].as_str().expect("fragment");
    assert!(!fragment.is_empty(), "the tail is a fragment, never empty");
    assert!(
        !listed.to_string().contains("sk-reloaded"),
        "the full key never reaches a listing: {listed}"
    );
    assert!(!listed.to_string().contains("sk-reloaded"));
}
