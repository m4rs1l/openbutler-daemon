//! The audit chain at the dispatch surface: an admin action leaves
//! evidence, refusals leave evidence, and the chain answers queries only
//! while it still links.
//!
//! The three promises: append-only growth with a verifiable chain (a
//! tampered middle line is detected), `audit.query` filters the newest
//! matching records, and every record carries who (`actor`), where
//! (`source`), and how it ended (`result`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::audit;
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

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

fn sample(event: &str, actor: &str, result: &str) -> openbutler_protocol::AuditRecord {
    audit::record(event, actor, "provider-a", result, "", "pipe", None)
}

#[test]
fn the_chain_grows_links_and_a_tampered_line_is_caught() {
    let dir = temp_data_dir("audit-chain");
    for (event, result) in [
        ("audit.login", "ok"),
        ("audit.key_changed", "ok"),
        ("audit.backup_taken", "failed"),
    ] {
        audit::append(&dir, sample(event, "local", result)).expect("appends");
    }
    let tail = audit::verify(&dir).expect("three linked records verify");
    assert_eq!(tail.len(), 64);

    // Edit one fact in the middle: every hash after it must fail.
    let path = audit::audit_path(&dir);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines[1] = lines[1].replace("\"ok\"", "\"denied\"");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let broken = audit::verify(&dir).expect_err("the edit must be caught");
    assert_eq!(broken, 1, "the first record that no longer links");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn query_answers_the_newest_matching_records() {
    let dir = temp_data_dir("audit-query");
    for (event, result) in [
        ("audit.login", "ok"),
        ("audit.login", "denied"),
        ("audit.pruned", "ok"),
        ("audit.login", "denied"),
    ] {
        audit::append(&dir, sample(event, "dev-TESTDEVICE", result)).expect("appends");
    }

    let records = audit::query(
        &dir,
        &audit::Filters {
            limit: 20,
            event: None,
            actor: None,
            result: Some("denied"),
            since: None,
            until: None,
        },
    );
    assert_eq!(records.len(), 2, "the two denied logins");
    assert_eq!(records[0]["event"], "audit.login");
    assert!(
        records[1]["ts"].as_str() >= records[0]["ts"].as_str(),
        "chronological"
    );

    let records = audit::query(
        &dir,
        &audit::Filters {
            limit: 1,
            event: None,
            actor: Some("dev-TESTDEVICE"),
            result: Some("ok"),
            since: None,
            until: None,
        },
    );
    assert_eq!(records.len(), 1, "limit takes the newest match");
    assert_eq!(
        records[0]["event"], "audit.pruned",
        "the newest ok under the actor filter"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_admin_action_leaves_pipe_evidence() {
    let dir = temp_data_dir("audit-dispatch");
    let host = Host::new();
    let mut state = bound_state();

    // `sessions.prune` refuses an empty payload — the arm still records
    // the attempt, actor `local`, source `pipe`.
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("sessions.prune"),
    ));
    assert!(!error.is_empty());

    let result = answer(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{result}");
    assert_eq!(records[0]["event"], "audit.pruned");
    assert_eq!(records[0]["result"], "failed");
    assert_eq!(records[0]["actor"], "local", "the host pipe's identity");
    assert_eq!(records[0]["source"], "pipe");
    assert_eq!(records[0]["code"], error, "the refusal is the evidence");
    assert!(records[0]["hash"].as_str().unwrap().len() == 64);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_remote_exposure_refusal_names_the_session_that_asked() {
    let dir = temp_data_dir("audit-refused");
    let host = Host::new();
    let mut state = bound_state();
    state.set_remote(true);
    state.set_actor("dev-ABCDEF123");

    // `admin.backup` is local-only: the gate refuses, and the refusal
    // itself is evidence with the asking session.
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("admin.backup"),
    ));
    assert!(error.contains("host machine only"), "{error}");

    let result = answer(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("event", "audit.refused"),
    ));
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{result}");
    assert_eq!(records[0]["actor"], "dev-ABCDEF123");
    assert_eq!(records[0]["source"], "tcp");
    assert_eq!(records[0]["result"], "denied");
    assert_eq!(records[0]["target"], "admin.backup");
    assert_eq!(records[0]["code"], "exposure");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn query_refusals_are_the_hosts_own_sentences() {
    let dir = temp_data_dir("audit-refusals");
    let host = Host::new();
    let mut state = DispatchState::new();

    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("limit", 0),
    ));
    assert_eq!(error, "limit must be a whole number between 1 and 1000.");

    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query").with("since", "never"),
    ));
    assert_eq!(error, "since must be an RFC 3339 timestamp.");

    let _ = std::fs::remove_dir_all(&dir);
}
