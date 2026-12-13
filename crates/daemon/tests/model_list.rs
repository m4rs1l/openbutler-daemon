//! `catalog.listToolModels` pins: the `--list-models` answer is composed on
//! the host - rows, counts, the slice and the narrowing sentence - and the
//! "can call tools" promise the source's help line made is actually kept.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::Arc;

use common::temp_data_dir;
use openbutler_daemon::catalog::{CatalogStore, FetchFuture, Transport, write_catalog_snapshot};
use openbutler_daemon::dispatch::{DispatchState, Host, handle};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

/// This action never fetches: the download is the boot warm's job.
struct NoNetwork;

impl Transport for NoNetwork {
    fn fetch(&self, _url: &'static str) -> FetchFuture {
        Box::pin(std::future::ready(Err(
            "no network in the model-list tests".to_owned(),
        )))
    }
}

fn payload() -> Value {
    json!({
        "providers": {
            "mock": {
                "name": "Mock Provider",
                "npm": "@ai-sdk/mock",
                "models": {
                    "mock-tools": { "name": "Mock Tools", "tool_call": true },
                    "mock-chat": { "name": "Mock Chat", "tool_call": false },
                    "mock-unknown": { "name": "Mock Unknown" }
                }
            }
        }
    })
}

fn seeded(tag: &str) -> std::path::PathBuf {
    let dir = temp_data_dir(tag);
    write_catalog_snapshot(&dir, &payload(), 1_700_000_000_000)
        .expect("writer accepts the fixture");
    dir
}

fn host_over(dir: &Path) -> Host {
    let host = Host::new();
    host.set_catalog(Arc::new(CatalogStore::with_transport(
        dir,
        Arc::new(NoNetwork),
    )));
    host.reload_settings(dir).expect("settings load");
    host
}

fn write_settings(dir: &Path, yaml: &str) {
    std::fs::write(dir.join("settings.yaml"), yaml).expect("settings fixture");
}

fn call(host: &Host, dir: &Path, payload: Value) -> DaemonResponse {
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new("m1", "catalog.listToolModels");
    request.payload = payload.as_object().cloned().unwrap_or_default();
    handle(host, dir, &mut state, &request)
}

fn answer(response: DaemonResponse) -> Value {
    match response {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got: {error}"),
    }
}

fn texts(answer: &Value) -> Vec<String> {
    answer["lines"]
        .as_array()
        .expect("lines array")
        .iter()
        .map(|line| line["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn only_models_the_catalog_marks_tool_capable_are_listed() {
    let dir = seeded("ml-tools");
    write_settings(&dir, "providers:\n  mock:\n    enabled: true\n");
    let host = host_over(&dir);

    let reply = answer(call(&host, &dir, json!({})));
    let lines = texts(&reply);
    assert!(
        lines[0].starts_with("\u{2500}\u{2500} Models (1) "),
        "header: {lines:?}"
    );
    let body = lines.join("\n");
    assert!(body.contains("mock-tools"), "{body}");
    // `tool_call: false` is out, and an absent flag on a catalog provider is
    // not assumed native - the promise the source's help line made.
    assert!(!body.contains("mock-chat"), "{body}");
    assert!(!body.contains("mock-unknown"), "{body}");
    assert_eq!(reply["total"], 1);
    assert_eq!(reply["shown"], 1);
}

#[test]
fn a_custom_endpoint_without_a_flag_counts_as_native() {
    let dir = seeded("ml-custom");
    write_settings(
        &dir,
        "providers:\n  custom:\n    enabled: true\n    url: https://custom.example/v1\n    npm: \"@ai-sdk/openai-compatible\"\n    models:\n      - my-model\n",
    );
    let host = host_over(&dir);

    let reply = answer(call(&host, &dir, json!({})));
    let body = texts(&reply).join("\n");
    // The source's `toolCallMode` rule (registry.ts L952): a provider the
    // catalog does not carry, configured with a package, is native.
    assert!(body.contains("custom"), "{body}");
    assert!(body.contains("my-model"), "{body}");
    assert_eq!(reply["total"], 1);
}

#[test]
fn the_filter_narrows_and_the_cap_explains_itself() {
    let dir = seeded("ml-narrow");
    write_settings(
        &dir,
        "providers:\n  mock:\n    enabled: true\n  custom:\n    enabled: true\n    npm: \"@ai-sdk/openai-compatible\"\n    models:\n      - my-model\n",
    );
    let host = host_over(&dir);

    let narrowed = answer(call(&host, &dir, json!({ "filter": "MY-MOD" })));
    let body = texts(&narrowed).join("\n");
    assert!(body.contains("my-model"), "{body}");
    assert!(!body.contains("mock-tools"), "{body}");
    assert_eq!(narrowed["shown"], 1);

    let capped = answer(call(&host, &dir, json!({ "limit": 1 })));
    let lines = texts(&capped);
    assert_eq!(capped["total"], 2);
    assert_eq!(capped["shown"], 1);
    assert!(
        lines.iter().any(|line| line
            == "2 models match; showing 1. Narrow it with --filter <term>, or raise the cap with --limit <n>."),
        "{lines:?}"
    );
}

#[test]
fn a_machine_without_providers_is_told_to_configure_one() {
    let dir = seeded("ml-empty");
    let host = host_over(&dir);

    let reply = answer(call(&host, &dir, json!({})));
    assert_eq!(
        texts(&reply),
        vec!["Configure a provider first: openbutler providers add <provider>".to_owned()]
    );
    assert_eq!(reply["total"], 0);
}

#[test]
fn a_machine_without_a_catalog_says_so() {
    let dir = temp_data_dir("ml-nocatalog");
    write_settings(&dir, "providers:\n  mock:\n    enabled: true\n");
    let host = Host::new();
    host.reload_settings(&dir).expect("settings load");

    let reply = answer(call(&host, &dir, json!({})));
    assert_eq!(
        texts(&reply),
        vec!["The model catalog is not available on this host.".to_owned()]
    );
}
