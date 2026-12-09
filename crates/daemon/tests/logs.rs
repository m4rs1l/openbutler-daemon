//! The log system's surfaces at dispatch: the host answers `logs.query`
//! from its own ring (never the client's file handles), and
//! `logs.set-level` changes the thresholds the host applies.
//!
//! The pins: the bare query's 20-record default newest first, the
//! `order: oldest` walk, every filter, the refusal sentences, and the
//! level snapshot the host returns after a change.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::dispatch::{self, Host};
use openbutler_daemon::logging::{Logger, log_path};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn request(action: &str) -> DaemonRequest {
    DaemonRequest::new("t-1", action)
}

fn answer(response: DaemonResponse) -> Value {
    match response {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got: {error}"),
    }
}

fn refusal(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

/// Writes `count` chronological records: event `host.started`, level
/// `info`, second-granularity stamps starting at 10:00:00.
fn seed(data_dir: &Path, count: usize) {
    let path = log_path(data_dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut body = String::new();
    for index in 0..count {
        body.push_str(
            &json!({
                "schema": 1,
                "event": "host.started",
                "eventid": format!("log-seed{index:05}"),
                "ts": format!("2026-11-30T10:00:{:02}.000Z", index % 60),
                "level": "info",
                "title": "host.started",
                "description": "seed",
                "code": "",
                "category": "host",
                "source": "daemon",
            })
            .to_string(),
        );
        body.push('\n');
    }
    std::fs::write(&path, body).unwrap();
}

#[test]
fn a_bare_query_answers_the_newest_twenty_newest_first() {
    let data_dir = temp_data_dir("logs-query-default");
    seed(&data_dir, 30);
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();

    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 20, "the default is the newest 20");
    // Newest first: the latest stamp opens the answer.
    assert_eq!(records.first().unwrap()["eventid"], "log-seed00029");
    assert_eq!(records.last().unwrap()["eventid"], "log-seed00010");
    let first = records.first().unwrap()["ts"].as_str().unwrap();
    let last = records.last().unwrap()["ts"].as_str().unwrap();
    assert!(first > last, "{first} must follow {last}");

    // The other end: `order: oldest` answers chronologically AND cuts its
    // window from the old side of the ring - the oldest 20 of 30, not the
    // newest 20 reversed (which would open at seed 10).
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query").with("order", "oldest"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 20, "the default limit holds");
    assert_eq!(records.first().unwrap()["eventid"], "log-seed00000");
    assert_eq!(records.last().unwrap()["eventid"], "log-seed00019");
    let first = records.first().unwrap()["ts"].as_str().unwrap();
    let last = records.last().unwrap()["ts"].as_str().unwrap();
    assert!(first < last, "{first} must precede {last}");

    // The order word is the host's to refuse.
    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query").with("order", "sideways"),
    ));
    assert_eq!(error, "order must be newest or oldest.");
}

#[test]
fn filters_narrow_the_window_and_bad_values_refuse() {
    let data_dir = temp_data_dir("logs-query-filters");
    seed(&data_dir, 5);
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();

    // A level the seed does not carry answers empty, not everything.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query").with("level", "error"),
    ));
    assert_eq!(result["records"].as_array().unwrap().len(), 0);

    // Exact event + a bound that fits the seed's window.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query")
            .with("event", "host.started")
            .with("limit", 2),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["eventid"], "log-seed00004", "newest first");
    assert_eq!(records[1]["eventid"], "log-seed00003");

    // A session the records do not carry answers empty.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query").with("session", "ses-CAFEBABE1"),
    ));
    assert_eq!(result["records"].as_array().unwrap().len(), 0);

    // Refusals are the host's own sentences.
    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query").with("limit", 0),
    ));
    assert_eq!(error, "limit must be a whole number between 1 and 1000.");

    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query").with("level", "verbose"),
    ));
    assert_eq!(error, "level must be error, warn, info, debug, or trace.");

    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.query").with("since", "yesterday"),
    ));
    assert_eq!(error, "since must be an RFC 3339 timestamp.");
}

#[test]
fn set_level_changes_the_thresholds_the_host_reports_back() {
    let data_dir = temp_data_dir("logs-set-level");
    let host = Host::new();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink_lines = std::sync::Arc::clone(&captured);
    host.set_logger(Logger::with_sink(
        openbutler_daemon::logging::Level::Info,
        move |line| sink_lines.lock().unwrap().push(line.to_owned()),
    ));
    let mut state = bound_state();
    state.trust_machine_identity();

    // Raise the global threshold to debug: the snapshot says so…
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.set-level").with("level", "debug"),
    ));
    assert_eq!(result["enabled"], true);
    assert_eq!(result["level"], "debug");

    // …and the shared state actually lets a debug record through — the
    // caller's own clone writes at the new threshold.
    host.logger().debug("host.started", serde_json::Map::new());
    assert_eq!(
        captured.lock().unwrap().len(),
        1,
        "the global level moved for every clone"
    );

    // A category override opens one lane only, then clears back.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.set-level")
            .with("category", "door")
            .with("level", "trace"),
    ));
    assert_eq!(result["categories"]["door"], "trace");

    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.set-level")
            .with("category", "door")
            .with("level", Value::Null),
    ));
    assert_eq!(
        result["categories"],
        json!({}),
        "null with a category clears the override"
    );

    // Refusals: unknown level word and a dotted category.
    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.set-level").with("level", "loud"),
    ));
    assert_eq!(error, "level must be error, warn, info, debug, or trace.");
    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("logs.set-level")
            .with("category", "door.panel")
            .with("level", "debug"),
    ));
    assert_eq!(
        error,
        "category must be a single lowercase segment under 64 bytes, without a dot."
    );
}
