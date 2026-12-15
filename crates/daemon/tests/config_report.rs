//! `config.report` pins: the manager screen's whole state computed by the
//! daemon — MCP rows, the two kv lines, the provider table (order, kind,
//! keys, tool counts), the default chain, the reasoning description, and
//! readiness.
//!
//! Sources: `cli-main.ts` `runConfig` (L169-213) / `showMcpServers`
//! (L380-396) / `formatApprovalMode` (L334) / `describeReasoningPreference`
//! (L158), `config-edit.ts` `summarizeProviders` (L50) and `readiness`
//! (L94-123), `usage/default-model.ts` (`resolveDefaultModel`), read
//! 2026-11-24.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::temp_data_dir;
use openbutler_daemon::catalog::{CatalogStore, FetchFuture, Transport, write_catalog_snapshot};
use openbutler_daemon::dispatch::{DispatchState, Host, handle};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

/// A transport that must never be reached by these tests.
struct DeadTransport;

impl Transport for DeadTransport {
    fn fetch(&self, _url: &'static str) -> FetchFuture {
        Box::pin(async { Err("no network in config tests".to_owned()) })
    }
}

/// One real download's worth of providers, shaped like models.dev.
fn catalog_payload() -> Value {
    json!({
        "providers": {
            "mock": {
                "name": "Mock Provider",
                "npm": "@ai-sdk/mock",
                "env": ["MOCK_API_KEY"],
                "models": {
                    "tool-a": { "name": "Tool A", "tool_call": true },
                    "tool-b": { "name": "Tool B", "tool_call": true },
                    "no-tools": { "name": "No Tools", "tool_call": false }
                }
            }
        }
    })
}

/// A transport that answers once with the payload and counts its calls.
struct CountingTransport {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    payload: Vec<u8>,
}

impl Transport for CountingTransport {
    fn fetch(&self, _url: &'static str) -> FetchFuture {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let payload = self.payload.clone();
        Box::pin(async move { Ok(payload) })
    }
}

fn write_settings(dir: &Path, yaml: &str) {
    std::fs::write(dir.join("settings.yaml"), yaml).unwrap();
}

fn request() -> DaemonRequest {
    DaemonRequest::new("r1", "config.report")
}

fn call(host: &Host, dir: &Path, state: &mut DispatchState) -> DaemonResponse {
    handle(host, dir, state, &request())
}

fn report_of(response: DaemonResponse) -> Value {
    let DaemonResponse::Success { result, .. } = response else {
        panic!("expected success, got {response:?}");
    };
    result
}

fn local_admin() -> DispatchState {
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    state
}

fn host_over(dir: &Path) -> Host {
    let host = Host::new();
    host.reload_settings(dir).expect("settings load");
    host
}

#[test]
fn mcp_rows_and_the_two_kv_lines_match_the_source() {
    let dir = temp_data_dir("cfg-mcp");
    let workspace = dir.to_string_lossy().into_owned();
    write_settings(
        &dir,
        &format!(
            "defaultWorkspaceRoot: {}\napprovalMode: auto-review\n",
            workspace
        ),
    );
    // Definitions are per-account now: the caller's own set rides the
    // report, the machine identity's set is empty (no fallback).
    let alice = openbutler_daemon::auth::UserStore::new(&dir)
        .create("alice", "correct horse battery")
        .expect("seed alice")
        .id;
    let account_dir = dir.join("accounts").join(&alice);
    std::fs::create_dir_all(&account_dir).unwrap();
    std::fs::write(
        account_dir.join("mcp.yaml"),
        "local:\n  transport: stdio\n  command: npx\n  args: [-y, server-files]\nremote:\n  transport: sse\n  url: https://mcp.example/sse\n",
    )
    .unwrap();
    let host = host_over(&dir);

    let mut scoped = DispatchState::new();
    scoped.set_user(alice.clone());
    scoped.set_capabilities(["status.read".to_owned()]);
    let report = report_of(call(&host, &dir, &mut scoped));

    let mcp = report["mcpServers"].as_array().unwrap();
    // Sorted id order (the account file is a BTreeMap; documented divergence).
    assert_eq!(mcp[0]["id"], "local");
    assert_eq!(mcp[0]["transport"], "stdio");
    assert_eq!(
        mcp[0]["endpoint"], "npx -y server-files",
        "a stdio endpoint is command plus args, space-joined"
    );
    assert_eq!(mcp[1]["id"], "remote");
    assert_eq!(mcp[1]["transport"], "sse");
    assert_eq!(mcp[1]["endpoint"], "https://mcp.example/sse");

    // The legacy `approvalMode: auto-review` seed composes into the
    // triple rows (host seed, daemon-computed).
    assert_eq!(report["sandboxMode"], "workspace-write");
    assert_eq!(report["approvalPolicy"], "on-request");
    assert_eq!(report["approvalsReviewer"], "auto-review");
    assert!(report.get("toolAccess").is_none(), "the old row is gone");
    let lines: Vec<String> = report["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["text"].as_str().unwrap_or("").to_owned())
        .collect();
    assert!(
        lines
            .iter()
            .any(|text| text.contains("Sandbox mode") && text.contains("Workspace write")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|text| text.contains("Approvals reviewer") && text.contains("Auto-review")),
        "{lines:?}"
    );

    // The machine identity sees no account's set.
    let machine = report_of(call(&host, &dir, &mut local_admin()));
    assert_eq!(machine["mcpServers"], json!([]));
}

#[test]
fn provider_rows_follow_the_stored_order_and_carry_kind_and_keys() {
    let dir = temp_data_dir("cfg-rows");
    write_settings(
        &dir,
        "providerOrder:\n\
         \x20 - second\n\
         \x20 - first\n\
         providers:\n\
         \x20 first:\n\
         \x20   enabled: true\n\
         \x20   url: http://127.0.0.1:9/v1\n\
         \x20 second:\n\
         \x20   enabled: false\n\
         defaultProvider: first\n\
         defaultModel: m1\n",
    );
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  first:\n    keys:\n      - k1\n      - k2\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let report = report_of(call(&host, &dir, &mut local_admin()));

    let rows = report["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], "second", "providerOrder decides the rows");
    assert_eq!(rows[1]["id"], "first");

    assert_eq!(rows[1]["keyCount"], 2);
    assert_eq!(rows[1]["custom"], true, "a url makes a provider custom");
    assert_eq!(rows[1]["url"], "http://127.0.0.1:9/v1");
    assert_eq!(rows[1]["ready"], true);

    assert_eq!(rows[0]["enabled"], false);
    assert_eq!(rows[0]["custom"], false);
    assert_eq!(rows[0]["ready"], false, "disabled is never ready");
}

#[test]
fn without_a_catalog_the_tool_count_is_unknown_not_zero() {
    let dir = temp_data_dir("cfg-unknown");
    write_settings(&dir, "providers:\n  mock:\n    enabled: true\n");
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let report = report_of(call(&host, &dir, &mut local_admin()));

    assert_eq!(report["catalogLoaded"], false);
    let rows = report["providers"].as_array().unwrap();
    assert!(
        rows[0]["toolCapableCount"].is_null(),
        "no catalog means no list to count: null, never zero"
    );
}

#[test]
fn a_loaded_catalog_counts_tool_capable_models_for_catalog_providers_only() {
    let dir = temp_data_dir("cfg-counts");
    write_catalog_snapshot(&dir, &catalog_payload(), 1_700_000_000_000).unwrap();
    write_settings(
        &dir,
        "providers:\n\
         \x20 mock:\n\
         \x20   enabled: true\n\
         \x20 local:\n\
         \x20   enabled: true\n\
         \x20   url: http://127.0.0.1:9/v1\n",
    );
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n  local:\n    keys:\n      - k\n",
    )
    .unwrap();
    let host = host_over(&dir);
    host.set_catalog(Arc::new(CatalogStore::with_transport(
        &dir,
        Arc::new(DeadTransport),
    )));
    let report = report_of(call(&host, &dir, &mut local_admin()));

    assert_eq!(report["catalogLoaded"], true);
    let rows = report["providers"].as_array().unwrap();
    let mock = rows.iter().find(|row| row["id"] == "mock").unwrap();
    let local = rows.iter().find(|row| row["id"] == "local").unwrap();
    assert_eq!(
        mock["toolCapableCount"], 2,
        "two of the three catalog models declare tool_call"
    );
    assert!(
        local["toolCapableCount"].is_null(),
        "a custom provider has no catalog list to count"
    );
}

#[test]
fn no_provider_is_the_source_refusal_pair() {
    let dir = temp_data_dir("cfg-empty");
    write_settings(&dir, "reasoning: high\n");
    let host = host_over(&dir);
    let report = report_of(call(&host, &dir, &mut local_admin()));

    assert_eq!(report["hasProviders"], false);
    assert_eq!(report["readiness"]["ready"], false);
    assert_eq!(
        report["readiness"]["problems"],
        json!(["No LLM provider is enabled with an API key."])
    );
    assert_eq!(
        report["readiness"]["hints"],
        json!(["Add a provider with: openbutler providers add <provider>"])
    );
    assert!(
        report.get("default").is_none(),
        "there is no default anywhere"
    );
}

#[test]
fn a_configured_provider_without_a_catalog_still_owes_the_catalog() {
    let dir = temp_data_dir("cfg-catalog-gap");
    write_settings(&dir, "providers:\n  mock:\n    enabled: true\n");
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let report = report_of(call(&host, &dir, &mut local_admin()));

    assert_eq!(report["readiness"]["ready"], false);
    assert_eq!(
        report["readiness"]["problems"],
        json!(["The model catalog has not been loaded, so no model can be verified."])
    );
    assert_eq!(
        report["readiness"]["hints"][0],
        "Load it: openbutler config  (needs network or a warm cache)"
    );
}

#[test]
fn a_custom_provider_is_ready_without_any_default_pair() {
    let dir = temp_data_dir("cfg-ready");
    write_settings(
        &dir,
        "providers:\n\
         \x20 mock:\n\
         \x20   enabled: true\n\
         \x20   url: http://127.0.0.1:9/v1\n",
    );
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let report = report_of(call(&host, &dir, &mut local_admin()));

    assert_eq!(report["readiness"]["ready"], true);
    assert_eq!(report["readiness"]["problems"], json!([]));
    assert!(report.get("default").is_none(), "no default is reported");
}

#[test]
fn the_reasoning_line_normalizes_auto_and_names_the_effective_variant() {
    let dir = temp_data_dir("cfg-reasoning");
    write_settings(
        &dir,
        "providers:\n\
         \x20 mock:\n\
         \x20   enabled: true\n\
         \x20   url: http://127.0.0.1:9/v1\n\
         reasoning: auto\n\
         showReasoning: false\n",
    );
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let report = report_of(call(&host, &dir, &mut local_admin()));
    assert_eq!(report["reasoning"], "default", "auto normalizes to default");
    assert_eq!(report["showReasoning"], false);

    // With a resolvable default pair, a stored effort echoes itself plus the
    // variant this build can express.
    write_settings(
        &dir,
        "providers:\n\
         \x20 mock:\n\
         \x20   enabled: true\n\
         \x20   url: http://127.0.0.1:9/v1\n\
         reasoning: high\n\
         defaultProvider: mock\n\
         defaultModel: m\n",
    );
    host.reload_settings(&dir).unwrap();
    let report = report_of(call(&host, &dir, &mut local_admin()));
    assert_eq!(report["reasoning"], "high");
    assert_eq!(report["showReasoning"], true, "absent means on");
}

#[test]
fn a_read_only_attachment_may_read_the_report() {
    let dir = temp_data_dir("cfg-viewonly");
    write_settings(&dir, "providers:\n  mock:\n    enabled: true\n");
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let mut state = local_admin();
    state.binding_key = Some("/ob/workspace".to_owned());
    state.read_only = true;
    let report = report_of(call(&host, &dir, &mut state));
    assert_eq!(report["hasProviders"], true);
}

#[tokio::test]
async fn the_first_report_starts_the_download_and_the_next_one_sees_it() {
    let dir = temp_data_dir("cfg-warm");
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transport = CountingTransport {
        calls: Arc::clone(&calls),
        payload: serde_json::to_vec(&catalog_payload()).unwrap(),
    };
    write_settings(&dir, "providers:\n  mock:\n    enabled: true\n");
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n",
    )
    .unwrap();
    let store = Arc::new(CatalogStore::with_transport(&dir, Arc::new(transport)));
    let host = host_over(&dir);
    host.set_catalog(Arc::clone(&store));

    let first = report_of(call(&host, &dir, &mut local_admin()));
    assert_eq!(first["catalogLoaded"], false);
    assert_eq!(
        first["catalogLoading"], true,
        "the first report starts the download and says so"
    );

    let mut loaded = false;
    for _ in 0..200 {
        if store.is_loaded() {
            loaded = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(loaded, "the background download finishes");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one download, never one per report"
    );

    let second = report_of(call(&host, &dir, &mut local_admin()));
    assert_eq!(second["catalogLoaded"], true);
    let rows = second["providers"].as_array().unwrap();
    assert_eq!(rows[0]["toolCapableCount"], 2);
}

#[test]
fn a_fresh_draft_starts_on_the_pair_it_was_opened_with() {
    let dir = temp_data_dir("cfg-draft");
    write_settings(
        &dir,
        "providers:\n\
         \x20 mock:\n\
         \x20   enabled: true\n\
         \x20   url: http://127.0.0.1:9/v1\n",
    );
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - k\n",
    )
    .unwrap();
    let host = host_over(&dir);
    let mut state = common::signed_in_state();
    state.binding_key = Some("/ob/workspace".to_owned());
    let mut request =
        DaemonRequest::new("r2", "session.new").with("bindingKey", json!("/ob/workspace"));
    request
        .payload
        .insert("providerId".to_owned(), json!("mock"));
    request
        .payload
        .insert("modelId".to_owned(), json!("remembered"));
    let response = handle(&host, &dir, &mut state, &request);
    assert!(
        matches!(response, DaemonResponse::Success { .. }),
        "{response:?}"
    );

    let id = state
        .current_session()
        .expect("the draft is current")
        .to_owned();
    let path: PathBuf = openbutler_daemon::state::record_path(&dir, &id).unwrap();
    let record = openbutler_daemon::state::read_session_record(&path, &id).unwrap();
    assert_eq!(
        record.meta.provider_id, "mock",
        "the draft carries the pair it was opened with"
    );
    assert_eq!(record.meta.model_id, "remembered");
}
