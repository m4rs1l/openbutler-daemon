//! `session.search` at the dispatch surface.
//!
//! Fail-before pins for the action: the rows a client would open, the tier
//! that produced them, the screen the host composed, and the validation
//! sentences. The search itself is pinned by `session_search.rs`; this file
//! proves the wire shape and the absence of a binding requirement.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{bound_state, session_id, temp_data_dir, with_binding, write_session};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn request(id: &str, action: &str, pairs: &[(&str, Value)]) -> DaemonRequest {
    let mut request = DaemonRequest::new(id, action);
    for (key, value) in pairs {
        request = request.with(*key, value.clone());
    }
    request
}

fn call(
    host: &Host,
    data_dir: &std::path::Path,
    state: &mut DispatchState,
    request: DaemonRequest,
) -> DaemonResponse {
    let request = with_binding(state, request);
    dispatch::handle(host, data_dir, state, &request)
}

fn success_result(response: DaemonResponse) -> Value {
    let DaemonResponse::Success { result, .. } = response else {
        panic!("expected a success envelope, got {response:?}");
    };
    result
}

fn failure_text(response: DaemonResponse) -> String {
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("expected a failure envelope, got {response:?}");
    };
    error
}

fn body(id: &str, title: &str, entries: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "id": "{id}",
  "title": "{title}",
  "createdAt": "2026-11-15T20:00:00.000Z",
  "updatedAt": "2026-11-15T20:00:00.000Z",
  "providerId": "test-provider",
  "modelId": "test-provider/test-model",
  "hasUserMessage": true,
  "entries": [ {entries} ],
  "conversation": []
}}"#
    )
}

/// A search answers with the row a client opens, the tier that produced it,
/// and the screen it prints — no client rebuilds either.
#[test]
fn a_search_answers_with_rows_and_the_composed_screen() {
    let root = temp_data_dir("search-action");
    let series = session_id(31);
    write_session(
        &root,
        &series,
        &body(
            &series,
            "Series",
            r#"{ "kind": "user", "text": "quantum computing memory notes" }"#,
        ),
    );
    let other = session_id(32);
    write_session(
        &root,
        &other,
        &body(
            &other,
            "Repetition",
            r#"{ "kind": "assistant", "text": "quantumium quantumium quantumium was done" }"#,
        ),
    );
    let host = Host::new();
    let mut state = bound_state();
    let response = call(
        &host,
        &root,
        &mut state,
        request(
            "r1",
            "session.search",
            &[("query", json!("quantum computing"))],
        ),
    );
    let result = success_result(response);
    // The phrase row cannot fill a page of eight, so the relaxed tier joins
    // it: the right row first, the weaker one named as weaker.
    assert_eq!(result["total"], 2, "{result}");
    assert_eq!(result["matches"][0]["sessionId"], series);
    assert_eq!(result["matches"][1]["sessionId"], other);
    assert_eq!(result["matches"][1]["tier"], "relaxed");
    assert_eq!(result["matches"][0]["entry"], 1);
    assert_eq!(result["matches"][0]["tier"], "phrase");
    assert_eq!(result["terms"], json!(["quantum", "computing"]));
    assert_eq!(result["dropped"], json!([]));

    let lines = result["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 4, "{result}");
    let header = lines[0]["text"].as_str().unwrap();
    assert!(
        header.starts_with("Search \"quantum computing\""),
        "{header}"
    );
    assert!(header.contains("phrase"), "{header}");
    let row = lines[1]["text"].as_str().unwrap();
    assert!(row.starts_with(&series), "{row}");
    let footer = lines[3]["text"].as_str().unwrap();
    assert_eq!(footer, "searched quantum, computing");
    assert_eq!(lines[3]["tone"], "info");
}

/// A sentence that only the relaxed tier can answer still comes back, and the
/// row says which tier it was.
#[test]
fn a_relaxed_hit_names_its_tier() {
    let root = temp_data_dir("search-action-relaxed");
    let docker_only = session_id(33);
    write_session(
        &root,
        &docker_only,
        &body(
            &docker_only,
            "Docker",
            r#"{ "kind": "assistant", "text": "docker is installed" }"#,
        ),
    );
    let host = Host::new();
    let mut state = bound_state();
    let result = success_result(call(
        &host,
        &root,
        &mut state,
        request(
            "r1",
            "session.search",
            &[("query", json!("docker install"))],
        ),
    ));
    assert_eq!(result["total"], 1, "{result}");
    assert_eq!(result["matches"][0]["tier"], "relaxed");
    assert!(
        result["lines"][0]["text"]
            .as_str()
            .unwrap()
            .contains("relaxed")
    );
}

/// Nothing found is a screen too, not an empty array a client has to explain.
#[test]
fn no_matches_composes_the_empty_sentence() {
    let root = temp_data_dir("search-action-empty");
    let id = session_id(34);
    write_session(
        &root,
        &id,
        &body(
            &id,
            "Something",
            r#"{ "kind": "assistant", "text": "unrelated text" }"#,
        ),
    );
    let host = Host::new();
    let mut state = bound_state();
    let result = success_result(call(
        &host,
        &root,
        &mut state,
        request("r1", "session.search", &[("query", json!("absentword"))]),
    ));
    assert_eq!(result["total"], 0);
    assert_eq!(result["matches"], json!([]));
    assert_eq!(result["lines"][0]["text"], "No matches for \"absentword\".");
}

#[test]
fn unicode_queries_use_utf8_bytes_and_js_integer_limits() {
    let root = temp_data_dir("search-action-unicode");
    let host = Host::new();
    let mut state = bound_state();

    let at_cap = call(
        &host,
        &root,
        &mut state,
        request("r1", "session.search", &[("query", json!("é".repeat(250)))]),
    );
    assert_eq!(success_result(at_cap)["total"], 0);

    let over_cap = call(
        &host,
        &root,
        &mut state,
        request("r2", "session.search", &[("query", json!("é".repeat(251)))]),
    );
    assert_eq!(
        failure_text(over_cap),
        "query must be a non-empty string under 500 bytes."
    );

    let float_limit = call(
        &host,
        &root,
        &mut state,
        request(
            "r3",
            "session.search",
            &[("query", json!("docker")), ("limit", json!(8.0))],
        ),
    );
    assert_eq!(success_result(float_limit)["total"], 0);
}

#[test]
fn the_request_is_validated_before_the_index_is_touched() {
    let root = temp_data_dir("search-action-validation");
    let host = Host::new();
    let mut state = bound_state();

    let empty = call(
        &host,
        &root,
        &mut state,
        request("r1", "session.search", &[("query", json!("   "))]),
    );
    assert_eq!(
        failure_text(empty),
        "query must be a non-empty string under 500 bytes."
    );

    let wide = call(
        &host,
        &root,
        &mut state,
        request(
            "r2",
            "session.search",
            &[("query", json!("docker")), ("limit", json!(500))],
        ),
    );
    assert_eq!(
        failure_text(wide),
        "limit must be an integer between 1 and 50."
    );

    let negative = call(
        &host,
        &root,
        &mut state,
        request(
            "r3",
            "session.search",
            &[("query", json!("docker")), ("offset", json!(-1))],
        ),
    );
    assert_eq!(
        failure_text(negative),
        "offset must be an integer between 0 and 9007199254740991."
    );
}
