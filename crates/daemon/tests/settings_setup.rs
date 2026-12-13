//! `settings.setup` — the atomic provider save: refusal wording, the
//! split-document contract (keys never touch `settings.yaml`), the
//! `withProviderFields` merge, removals, and keyless upserts.
//!
//! A new contract rather than a port (the source wrote the files from the
//! CLI), so the pins are the payload validation and the pair save.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::fs;
use std::path::Path;

use common::temp_data_dir;
use openbutler_daemon::dispatch::{self, Host};
use openbutler_daemon::settings::{load_secrets, load_settings};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

const KEY: &str = "sk-fixture-do-not-leak-0123456789";
const URL: &str = "http://127.0.0.1:9999/v1";

/// One setup call on a fresh host: every run reloads from disk, the way
/// two separate saves would.
fn setup(dir: &Path, id: &str, payload: Value) -> DaemonResponse {
    let host = Host::new();
    let mut state = dispatch::DispatchState::new();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new(id, "settings.setup");
    if let Value::Object(fields) = payload {
        for (key, value) in fields {
            request.payload.insert(key, value);
        }
    }
    dispatch::handle(&host, dir, &mut state, &request)
}

fn refusal(dir: &Path, id: &str, payload: Value) -> String {
    match setup(dir, id, payload) {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got {result}"),
    }
}

fn provider(id: &str, keys: Vec<Value>) -> Value {
    json!({ "id": id, "keys": keys })
}

#[test]
fn providers_must_be_a_bounded_array() {
    let dir = temp_data_dir("setup-array");
    assert_eq!(
        refusal(&dir, "s1", json!({ "providers": "mock" })),
        "settings.setup providers must be an array of at most 32 entries."
    );
    let too_many: Vec<Value> = (0..33).map(|_| provider("p", vec![json!("k")])).collect();
    assert_eq!(
        refusal(&dir, "s2", json!({ "providers": too_many })),
        "settings.setup providers must be an array of at most 32 entries."
    );
    // Validation runs before any write: a refused run creates nothing.
    assert!(
        !dir.join("settings.yaml").exists() && !dir.join("config.yaml").exists(),
        "a refused payload writes no documents"
    );
}

#[test]
fn entries_must_be_mappings_with_id_and_keys() {
    let dir = temp_data_dir("setup-entry");
    assert_eq!(
        refusal(&dir, "e1", json!({ "providers": ["mock"] })),
        "providers[0] must be a mapping with id and keys."
    );
    assert_eq!(
        refusal(&dir, "e2", json!({ "providers": [{ "keys": [KEY] }] })),
        "providers[0].id must be a non-empty string under 256 bytes."
    );
    assert_eq!(
        refusal(
            &dir,
            "e3",
            json!({ "providers": [{ "id": "  ", "keys": [KEY] }] })
        ),
        "providers[0].id must be a non-empty string under 256 bytes."
    );
    assert_eq!(
        refusal(
            &dir,
            "e4",
            json!({ "providers": [{ "id": "mock", "keys": "k" }] })
        ),
        "providers[0].keys must be an array of at most 16 strings under 4096 bytes each."
    );
    // An empty key list is a keyless upsert, not a refusal: the
    // provider's existing credentials stay untouched.
    assert!(matches!(
        setup(
            &dir,
            "e5",
            json!({ "providers": [{ "id": "mock", "keys": [] }] })
        ),
        DaemonResponse::Success { .. }
    ));
    assert_eq!(
        refusal(
            &dir,
            "e6",
            json!({ "providers": [{ "id": "mock", "keys": [42] }] })
        ),
        "providers[0].keys must be a non-empty array of at most 16 strings under 4096 bytes each."
    );
}

#[test]
fn bounded_fields_refuse_by_name() {
    let dir = temp_data_dir("setup-bounds");
    let long_url = "a".repeat(2049);
    assert_eq!(
        refusal(
            &dir,
            "b1",
            json!({ "providers": [{ "id": "mock", "keys": [KEY], "url": long_url }] })
        ),
        "providers[0].url must be a string under 2048 bytes."
    );
    let long_npm = "a".repeat(257);
    assert_eq!(
        refusal(
            &dir,
            "b2",
            json!({ "providers": [{ "id": "mock", "keys": [KEY], "npm": long_npm }] })
        ),
        "providers[0].npm must be a string under 256 bytes."
    );
    // The legacy default keys are ignored now, so both payloads are
    // simply empty saves — refused by the empty-call rule.
    assert_eq!(
        refusal(
            &dir,
            "b3",
            json!({ "providers": [], "defaultProvider": "" })
        ),
        "settings.setup providers must be an array of at most 32 entries."
    );
    assert_eq!(
        refusal(&dir, "b4", json!({ "providers": [], "defaultModel": 7 })),
        "settings.setup providers must be an array of at most 32 entries."
    );
}

#[test]
fn sixteen_keys_pass_the_boundary() {
    let dir = temp_data_dir("setup-boundary");
    let keys: Vec<Value> = (0..16).map(|i| json!(format!("k{i}"))).collect();
    match setup(
        &dir,
        "boundary",
        json!({ "providers": [provider("mock", keys)] }),
    ) {
        DaemonResponse::Success { .. } => {}
        DaemonResponse::Failure { error, .. } => {
            panic!("sixteen keys are inside the bound: {error}")
        }
    }
}

#[test]
fn the_pair_is_written_split_and_merges_in_memory() {
    let dir = temp_data_dir("setup-split");
    let DaemonResponse::Success { result, .. } = setup(
        &dir,
        "split-1",
        json!({
            "providers": [json!({ "id": "mock", "keys": [KEY], "url": URL })],
            "defaultProvider": "mock",
            "defaultModel": "mock/model-a",
        }),
    ) else {
        panic!("the happy path must succeed");
    };
    assert!(
        result["settingsFile"]
            .as_str()
            .unwrap()
            .ends_with("settings.yaml"),
        "the answer names the settings file"
    );
    assert!(
        result["configFile"]
            .as_str()
            .unwrap()
            .ends_with("config.yaml"),
        "the answer names the config file"
    );

    let settings_text = fs::read_to_string(dir.join("settings.yaml")).unwrap();
    let config_text = fs::read_to_string(dir.join("config.yaml")).unwrap();
    assert!(
        settings_text.contains("mock"),
        "the provider is in settings"
    );
    assert!(settings_text.contains(URL), "the url is in settings");
    assert!(
        !settings_text.contains(KEY),
        "the key never reaches settings.yaml"
    );
    assert!(config_text.contains(KEY), "the key lives in config.yaml");

    // Split on disk, merged in memory: a load reassembles both halves.
    let settings = load_settings(&dir).unwrap();
    let provider = &settings.providers["mock"];
    assert!(provider.enabled, "enabled defaults to true");
    assert_eq!(provider.url.as_deref(), Some(URL));
    assert_eq!(
        provider.keys,
        vec![KEY.to_owned()],
        "the load merges keys back"
    );
    assert_eq!(settings.provider_order, vec!["mock".to_owned()]);
    assert!(
        settings.providers["mock"].models.is_none(),
        "setup remembers no models: there is no default pair to remember"
    );
    let secrets = load_secrets(&dir).unwrap();
    assert_eq!(secrets.providers["mock"].keys, vec![KEY.to_owned()]);
}

#[test]
fn second_run_merges_appends_order_and_replaces_keys() {
    let dir = temp_data_dir("setup-merge");
    let first = setup(
        &dir,
        "merge-1",
        json!({ "providers": [json!({ "id": "alpha", "keys": ["k1"], "url": URL })] }),
    );
    assert!(matches!(first, DaemonResponse::Success { .. }));

    // A provider the order never named is appended; the untouched provider
    // keeps its url (absent field = previous value).
    let second = setup(
        &dir,
        "merge-2",
        json!({
            "providers": [provider("beta", vec![json!("k2")])],
            "defaultProvider": "beta",
        }),
    );
    assert!(matches!(second, DaemonResponse::Success { .. }));

    // Re-running the same provider replaces keys and keeps the order free
    // of duplicates; an empty url is an absent patch, not a deletion.
    let third = setup(
        &dir,
        "merge-3",
        json!({ "providers": [json!({ "id": "alpha", "keys": ["k3"], "url": "" })] }),
    );
    assert!(matches!(third, DaemonResponse::Success { .. }));

    let settings = load_settings(&dir).unwrap();
    assert_eq!(
        settings.provider_order,
        vec!["alpha".to_owned(), "beta".to_owned()],
        "append-only order, no duplicates"
    );
    let alpha = &settings.providers["alpha"];
    assert_eq!(
        alpha.url.as_deref(),
        Some(URL),
        "an empty url never deletes"
    );
    assert_eq!(
        alpha.keys,
        vec!["k3".to_owned()],
        "an incoming key list replaces"
    );
    assert_eq!(
        settings.providers["beta"].keys,
        vec!["k2".to_owned()],
        "the untouched provider keeps its keys"
    );
}

#[test]
fn empty_url_never_reaches_the_document() {
    let dir = temp_data_dir("setup-nourl");
    let DaemonResponse::Success { .. } = setup(
        &dir,
        "nourl",
        json!({ "providers": [json!({ "id": "mock", "keys": [KEY], "url": "" })] }),
    ) else {
        panic!("an empty url is an absent patch, not an error");
    };
    let settings_text = fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(
        !settings_text.contains("url"),
        "no url line is written for an absent patch"
    );
    let settings = load_settings(&dir).unwrap();
    assert!(settings.providers["mock"].url.is_none());
}

#[test]
fn a_repeated_key_is_stored_once() {
    // One key is one credential: the host owns the store's shape, so a
    // repeated entry never reaches the document regardless of which client
    // sent it.
    let dir = temp_data_dir("setup-key-dedupe");
    let payload = json!({
        "providers": [{ "id": "mock", "keys": [KEY, KEY, "  sk-other-do-not-leak  ", KEY] }]
    });
    let DaemonResponse::Success { .. } = setup(&dir, "d1", payload) else {
        panic!("expected success");
    };
    let secrets = load_secrets(&dir).unwrap();
    assert_eq!(
        secrets.providers["mock"].keys,
        vec![KEY.to_owned(), "sk-other-do-not-leak".to_owned()]
    );
}

/// One review call: the screen shown before the save.
fn review(dir: &Path, id: &str, payload: Value) -> DaemonResponse {
    let host = Host::new();
    let mut state = dispatch::DispatchState::new();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new(id, "settings.setup.review");
    if let Value::Object(fields) = payload {
        for (key, value) in fields {
            request.payload.insert(key, value);
        }
    }
    dispatch::handle(&host, dir, &mut state, &request)
}

fn lines(response: DaemonResponse) -> Vec<String> {
    match response {
        DaemonResponse::Success { result, .. } => result["lines"]
            .as_array()
            .expect("lines must be an array")
            .iter()
            .map(|line| {
                assert_eq!(line["tone"], "plain", "every review line is plain");
                line["text"].as_str().expect("text").to_owned()
            })
            .collect(),
        DaemonResponse::Failure { error, .. } => panic!("expected lines, got {error}"),
    }
}

#[test]
fn review_composes_the_screen_and_writes_nothing() {
    let dir = temp_data_dir("setup-review");
    let payload = json!({
        "providers": [provider("mock", vec![json!("k1")]), provider("acme", vec![json!("k1"), json!("k2")])],
        "defaultProvider": "mock",
        "defaultModel": "mock/model-a",
    });
    let bar = format!("\u{2500}\u{2500} Review {}", "\u{2500}".repeat(47));
    assert_eq!(
        lines(review(&dir, "r1", payload)),
        vec![
            String::new(),
            bar,
            "  \u{b7} on mock \u{2014} 1 key".to_owned(),
            "  \u{b7} on acme \u{2014} 2 keys".to_owned(),
            String::new(),
        ]
    );
    // A review is a question, not a write: neither document appears.
    assert!(!dir.join("settings.yaml").exists());
    assert!(!dir.join("config.yaml").exists());
}

#[test]
fn review_answers_the_empty_set() {
    let dir = temp_data_dir("setup-review-empty");
    let rendered = lines(review(&dir, "r2", json!({ "providers": [] })));
    assert!(
        !rendered.iter().any(|line| line.contains("Default model")),
        "no default row anywhere: {rendered:?}"
    );
    assert!(rendered.contains(&"  \u{b7} no provider configured".to_owned()));
}

#[test]
fn review_refuses_what_the_save_would() {
    let dir = temp_data_dir("setup-review-refuse");
    assert_eq!(
        refusal_of(review(&dir, "r3", json!({ "providers": "mock" }))),
        "settings.setup providers must be an array of at most 32 entries."
    );
}

/// One provider may appear once: the merge keeps the last value for a
/// repeated id, so the earlier entry's keys would vanish without a word.
#[test]
fn a_repeated_provider_id_is_refused() {
    let dir = temp_data_dir("setup-duplicate-id");
    assert_eq!(
        refusal(
            &dir,
            "s-dup",
            json!({
                "providers": [
                    provider("mock", vec![json!("sk-one")]),
                    provider("mock", vec![json!("sk-two")]),
                ]
            })
        ),
        "settings.setup providers must have unique ids."
    );
}

/// The credential invariant now follows the account: a signed-in remote
/// session writes the same secret store a local save writes, through the
/// same action and the same parser.
#[test]
fn a_signed_in_remote_session_may_write_credentials_through_setup() {
    let dir = temp_data_dir("setup-remote");
    let host = Host::new();
    let mut state = dispatch::DispatchState::new();
    common::admit_as_admin(&mut state);
    let mut request = DaemonRequest::new("s-remote", "settings.setup");
    request.payload.insert(
        "providers".to_owned(),
        json!([provider("mock", vec![json!(KEY)])]),
    );
    let response = dispatch::handle(&host, &dir, &mut state, &request);
    assert!(
        !matches!(response, DaemonResponse::Failure { .. }),
        "{response:?}"
    );
    let secrets = std::fs::read_to_string(dir.join("config.yaml")).unwrap();
    assert!(secrets.contains(KEY), "{secrets}");
    let settings = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(!settings.contains(KEY), "the key reached settings.yaml");
}

fn refusal_of(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got {result}"),
    }
}

#[test]
fn a_keyless_upsert_keeps_the_stored_credentials() {
    let dir = temp_data_dir("setup-keyless");
    let first = setup(
        &dir,
        "keyless-1",
        json!({ "providers": [provider("mock", vec![json!("k1")])] }),
    );
    assert!(matches!(first, DaemonResponse::Success { .. }));
    let second = setup(
        &dir,
        "keyless-2",
        json!({ "providers": [json!({ "id": "mock", "keys": [] })] }),
    );
    assert!(matches!(second, DaemonResponse::Success { .. }));

    let settings = load_settings(&dir).unwrap();
    assert_eq!(
        settings.providers["mock"].keys,
        vec!["k1".to_owned()],
        "an empty key list is not a credential deletion"
    );
}

#[test]
fn remove_providers_deletes_the_record_and_its_keys() {
    let dir = temp_data_dir("setup-remove");
    let first = setup(
        &dir,
        "remove-1",
        json!({
            "providers": [
                provider("alpha", vec![json!("k1")]),
                provider("beta", vec![json!("k2")]),
            ]
        }),
    );
    assert!(matches!(first, DaemonResponse::Success { .. }));

    let second = setup(
        &dir,
        "remove-2",
        json!({ "providers": [], "removeProviders": ["beta"] }),
    );
    assert!(matches!(second, DaemonResponse::Success { .. }));

    let settings = load_settings(&dir).unwrap();
    assert_eq!(
        settings.providers.keys().cloned().collect::<Vec<_>>(),
        vec!["alpha".to_owned()],
        "only the kept provider remains"
    );
    assert_eq!(settings.provider_order, vec!["alpha".to_owned()]);
    let secrets = load_secrets(&dir).unwrap();
    assert!(
        !secrets.providers.contains_key("beta"),
        "its keys die with it"
    );
}
