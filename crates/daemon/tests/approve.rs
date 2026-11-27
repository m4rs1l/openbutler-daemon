//! `auto_review.approve` pins: the empty note, the numbered table, the
//! one-shot approval and the refusal for a row that does not exist.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::auto_review::approvals::{
    Denial, consume_approval, fingerprint, record_denial,
};
use openbutler_daemon::dispatch::{DispatchState, Host, handle};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn call(dir: &std::path::Path, payload: Value) -> DaemonResponse {
    let host = Host::new();
    let mut state = DispatchState::new();
    let mut request = DaemonRequest::new("a1", "auto_review.approve");
    request.payload = payload.as_object().cloned().unwrap_or_default();
    handle(&host, dir, &mut state, &request)
}

fn answer(response: DaemonResponse) -> Value {
    match response {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success: {error}"),
    }
}

fn error(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a failure: {result}"),
    }
}

fn texts(answer: &Value) -> Vec<String> {
    answer["lines"]
        .as_array()
        .expect("lines")
        .iter()
        .map(|line| line["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn denial(command: &str) -> Denial {
    Denial {
        fingerprint: fingerprint("execute_command", &json!({ "command": command }), "/w"),
        tool: "execute_command".to_owned(),
        input_preview: command.to_owned(),
        workspace: "/w".to_owned(),
        reason: "the target was chosen by the agent".to_owned(),
        denied_at_ms: 1_700_000_000_000,
    }
}

#[test]
fn an_empty_list_says_so() {
    let dir = temp_data_dir("approve-empty");
    let reply = answer(call(&dir, json!({})));
    assert_eq!(texts(&reply), vec!["No recent auto-review denials."]);
}

#[test]
fn the_list_numbers_the_rows_and_points_at_the_remedy() {
    let dir = temp_data_dir("approve-list");
    record_denial(&dir, denial("echo one")).unwrap();
    record_denial(&dir, denial("echo two")).unwrap();

    let reply = answer(call(&dir, json!({})));
    let lines = texts(&reply);
    assert!(
        lines[0].starts_with("\u{2500}\u{2500} Recent auto-review denials "),
        "{lines:?}"
    );
    let body = lines.join("\n");
    assert!(body.contains("execute_command"), "{body}");
    assert!(body.contains(" 1 "), "the rows are numbered: {body}");
    assert!(body.contains(" 2 "), "{body}");
    assert!(
        lines.last().unwrap().contains("openbutler approve <n>"),
        "{lines:?}"
    );
}

#[test]
fn approving_a_row_answers_once() {
    let dir = temp_data_dir("approve-once");
    let entry = denial("echo one");
    record_denial(&dir, entry.clone()).unwrap();

    let reply = answer(call(&dir, json!({ "index": 1 })));
    let lines = texts(&reply);
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].contains("Approved `execute_command` for one retry."),
        "{lines:?}"
    );
    // The marker is real and single-use.
    assert!(consume_approval(&dir, &entry.fingerprint));
    assert!(!consume_approval(&dir, &entry.fingerprint));
}

#[test]
fn approving_a_row_that_does_not_exist_is_refused_with_the_remedy() {
    let dir = temp_data_dir("approve-missing");
    let message = error(call(&dir, json!({ "index": 9 })));
    assert!(message.contains("openbutler approve"), "{message}");
}
