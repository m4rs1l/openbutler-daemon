//! `auto_review.approve` pins: the empty note, the numbered table, the
//! one-shot approval and the refusal for a row that does not exist.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::auto_review::approvals::{
    Denial, consume_approval, fingerprint, record_denial,
};
use openbutler_daemon::dispatch::{Host, handle};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn call(dir: &std::path::Path, payload: Value) -> DaemonResponse {
    let host = Host::new();
    let mut state = common::signed_in_state();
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
    denial_for(command, "")
}

fn denial_for(command: &str, user_id: &str) -> Denial {
    Denial {
        fingerprint: fingerprint("execute_command", &json!({ "command": command }), "/w"),
        tool: "execute_command".to_owned(),
        input_preview: command.to_owned(),
        workspace: "/w".to_owned(),
        reason: "the target was chosen by the agent".to_owned(),
        denied_at_ms: 1_700_000_000_000,
        user_id: user_id.to_owned(),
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
    assert!(consume_approval(&dir, &entry.fingerprint, ""));
    assert!(!consume_approval(&dir, &entry.fingerprint, ""));
}

#[test]
fn approving_a_row_that_does_not_exist_is_refused_with_the_remedy() {
    let dir = temp_data_dir("approve-missing");
    let message = error(call(&dir, json!({ "index": 9 })));
    assert!(message.contains("openbutler approve"), "{message}");
}

// --- Account scope: a denial belongs to the account whose session
// was denied. A member lists and approves only its own; the index
// counts inside that scoped list; the marker answers only for the
// owner account. The sessions.any holder (the signed-in admin
// above) keeps the whole list.

fn member_call(dir: &std::path::Path, user_id: &str, payload: Value) -> DaemonResponse {
    use openbutler_daemon::auth::UserStore;
    use openbutler_daemon::dispatch::DispatchState;

    let mut state = DispatchState::new();
    state.set_remote(true);
    state.set_user(user_id);
    let (role, capabilities) = UserStore::new(dir)
        .role_and_capabilities(user_id)
        .expect("the store answers");
    state.set_role(&role);
    state.set_capabilities(capabilities);
    let host = Host::new();
    let mut request = DaemonRequest::new("a1", "auto_review.approve");
    request.payload = payload.as_object().cloned().unwrap_or_default();
    handle(&host, dir, &mut state, &request)
}

fn member_fixture(dir: &std::path::Path) {
    use openbutler_daemon::auth::UserStore;

    UserStore::new(dir)
        .create("owner", "correct horse battery")
        .unwrap();
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    for (id, name) in [("usr-MEMBER-A01", "alice"), ("usr-MEMBER-B01", "bob")] {
        connection
            .execute(
                "INSERT INTO users
                 (id, username, password_hash, role, enabled, created_at, updated_at)
                 VALUES (?1, ?2, 'placeholder-not-a-verifier', 'member', 1,
                         '2026-12-02T00:00:00.000Z', '2026-12-02T00:00:00.000Z')",
                rusqlite::params![id, name],
            )
            .unwrap();
    }
}

#[test]
fn a_member_lists_and_approves_only_its_own_denials() {
    let dir = temp_data_dir("approve-account-scope");
    member_fixture(&dir);
    let a_denial = denial_for("echo alice", "usr-MEMBER-A01");
    let b_denial = denial_for("echo bob", "usr-MEMBER-B01");
    record_denial(&dir, a_denial.clone()).unwrap();
    record_denial(&dir, b_denial.clone()).unwrap();

    // B lists: only B's row is numbered, inside B's scope.
    let reply = answer(member_call(&dir, "usr-MEMBER-B01", json!({})));
    let body = texts(&reply).join("\n");
    assert!(body.contains(" 1 "), "B's denial is #1 in B's list: {body}");
    assert!(
        !body.contains(" 2 "),
        "A's denial is not in B's list: {body}"
    );

    // B approves #1 — that is B's own denial, never A's.
    let reply = answer(member_call(&dir, "usr-MEMBER-B01", json!({ "index": 1 })));
    assert!(
        texts(&reply)[0].contains("Approved `execute_command`"),
        "{reply:?}"
    );
    assert!(consume_approval(
        &dir,
        &b_denial.fingerprint,
        "usr-MEMBER-B01"
    ));
    assert!(!consume_approval(
        &dir,
        &a_denial.fingerprint,
        "usr-MEMBER-A01"
    ));

    // A approves its own #1; the marker answers for A only.
    let reply = answer(member_call(&dir, "usr-MEMBER-A01", json!({ "index": 1 })));
    assert!(
        texts(&reply)[0].contains("Approved `execute_command`"),
        "{reply:?}"
    );
    assert!(!consume_approval(
        &dir,
        &a_denial.fingerprint,
        "usr-MEMBER-B01"
    ));
    assert!(consume_approval(
        &dir,
        &a_denial.fingerprint,
        "usr-MEMBER-A01"
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_member_cannot_approve_past_its_own_list() {
    let dir = temp_data_dir("approve-account-missing");
    member_fixture(&dir);
    record_denial(&dir, denial_for("echo alice", "usr-MEMBER-A01")).unwrap();

    // B has no denials at all: #1 in B's scope does not exist, even
    // though the machine-wide list holds A's row.
    let message = error(member_call(&dir, "usr-MEMBER-B01", json!({ "index": 1 })));
    assert!(message.contains("no denial 1"), "{message}");

    let _ = std::fs::remove_dir_all(&dir);
}
