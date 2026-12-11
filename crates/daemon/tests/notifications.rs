//! The notification inbox at dispatch: the host stores, composes and
//! pushes; a client emits and reads through the three actions, and a
//! view-only session reads but never produces.
//!
//! The pins: the roundtrip with its marks and counts, the one-key-one-row
//! dedupe, the view-only split, the status count, the redaction of
//! credential-shaped extras, and the host's refusal sentences.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::dispatch::{self, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn request(action: &str) -> DaemonRequest {
    DaemonRequest::new("n-1", action)
}

fn answer(response: DaemonResponse) -> Value {
    match response {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got: {error}"),
    }
}

/// Regression (security hunt): `extra` had no size cap in the
/// service validation — every other field is capped (title, body,
/// dedupeKey) — so a member could store frame-sized blobs per
/// emit at the pace refill rate, filling the state database.
/// The serialized extra now caps at 16 KiB with its own sentence.
#[test]
fn an_oversized_extra_is_refused() {
    let data_dir = temp_data_dir("notif-extra-cap");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "update.available")
            .with("title", "big extra")
            .with("extra", json!({ "pad": "x".repeat(64 * 1024) })),
    ));
    assert!(
        error.contains("extra"),
        "the refusal names the field: {error}"
    );
    let _ = std::fs::remove_dir_all(&data_dir);
}

fn refusal(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

#[test]
fn emit_stores_lists_and_marks_read() {
    let data_dir = temp_data_dir("notif-roundtrip");
    let host = Host::new();
    let mut state = common::signed_in_state();

    // The empty inbox: the honest sentence and a zero count.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.list"),
    ));
    assert_eq!(result["unread"], 0);
    assert_eq!(result["lines"][0]["text"], "No notifications.");

    // Produce one.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "update.available")
            .with("level", "info")
            .with("title", "A new release exists")
            .with("body", "v0.0.12 is out."),
    ));
    assert_eq!(result["deduped"], false);
    let id = result["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("notif-"), "the id carries its prefix");
    assert_eq!(result["notification"]["read"], false);
    assert!(
        result["notification"]["createdAt"].is_string(),
        "the view carries createdAt in camelCase"
    );
    assert!(
        result["notification"]["created_at"].is_null(),
        "the wire name is camelCase, never snake"
    );

    // List shows it unread, newest first, with the unread mark.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.list"),
    ));
    assert_eq!(result["unread"], 1);
    let rows = result["notifications"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], id.as_str());
    let line = result["lines"][0]["text"].as_str().unwrap();
    assert!(line.starts_with('○'), "the unread mark leads: {line}");

    // Mark that one read.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.mark-read").with("notificationId", id.as_str()),
    ));
    assert_eq!(result["marked"], 1);

    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.list"),
    ));
    assert_eq!(result["unread"], 0, "the count follows the read state");
    let line = result["lines"][0]["text"].as_str().unwrap();
    assert!(line.starts_with('●'), "the read mark leads: {line}");

    // unreadOnly hides what is read; the row itself stays.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.list").with("unreadOnly", true),
    ));
    assert_eq!(result["notifications"].as_array().unwrap().len(), 0);
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.list"),
    ));
    assert_eq!(result["notifications"].as_array().unwrap().len(), 1);

    std::fs::remove_dir_all(&data_dir).unwrap();
}

#[test]
fn the_same_dedupe_key_lands_once() {
    let data_dir = temp_data_dir("notif-dedupe");
    let host = Host::new();
    let mut state = common::signed_in_state();

    let first = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "update.available")
            .with("title", "v0.0.12")
            .with("dedupeKey", "update:0.0.12"),
    ));
    assert_eq!(first["deduped"], false);

    let second = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "update.available")
            .with("title", "v0.0.12")
            .with("dedupeKey", "update:0.0.12"),
    ));
    assert_eq!(second["deduped"], true, "the second lands on the first");
    assert_eq!(second["id"], first["id"], "the existing row comes back");

    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.list"),
    ));
    assert_eq!(
        result["notifications"].as_array().unwrap().len(),
        1,
        "one key, one row, ever"
    );
    assert_eq!(result["unread"], 1);

    std::fs::remove_dir_all(&data_dir).unwrap();
}

#[test]
fn a_view_only_session_reads_but_never_produces() {
    let data_dir = temp_data_dir("notif-viewonly");
    let host = Host::new();
    let mut state = common::signed_in_state();
    state.read_only = true;

    // Reading is view-only: the list answers.
    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.list"),
    ));
    assert_eq!(result["unread"], 0);

    // Producing is not: emit refuses with the fixed sentence…
    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "update.available")
            .with("title", "no"),
    ));
    assert_eq!(error, "This subagent session is view-only.");

    // …and so does marking, whatever the id.
    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.mark-read").with("all", true),
    ));
    assert_eq!(error, "This subagent session is view-only.");

    // Nothing landed: the inbox stayed empty.
    assert_eq!(
        crate_notifications_unread(&data_dir),
        0,
        "a refused emit writes nothing"
    );

    std::fs::remove_dir_all(&data_dir).unwrap();
}

/// The service's count, called directly — the store check behind the gate.
fn crate_notifications_unread(data_dir: &std::path::Path) -> usize {
    openbutler_daemon::notifications::unread_count(data_dir, None)
}

#[test]
fn status_carries_the_unread_count() {
    let data_dir = temp_data_dir("notif-status");
    let host = Host::new();
    let mut state = common::signed_in_state();

    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("status"),
    ));
    assert_eq!(result["notifications"]["unread"], 0);

    answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "schedule.done")
            .with("title", "Backup finished"),
    ));

    let result = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("status"),
    ));
    assert_eq!(
        result["notifications"]["unread"], 1,
        "the daemon counts; the client only reads"
    );

    std::fs::remove_dir_all(&data_dir).unwrap();
}

#[test]
fn credential_shaped_extra_never_persists() {
    let data_dir = temp_data_dir("notif-redact");
    let host = Host::new();
    let mut state = common::signed_in_state();

    answer(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "door.denied")
            .with("title", "A key was rejected")
            .with(
                "extra",
                json!({"api_key": "sk-live-should-not-persist", "attempts": 3}),
            ),
    ));

    let connection = rusqlite::Connection::open(data_dir.join("openbutler.db")).unwrap();
    let stored: String = connection
        .query_row(
            "SELECT extra_json FROM openbutler_notifications LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !stored.contains("should-not-persist"),
        "the credential never reaches the disk: {stored}"
    );
    assert!(
        stored.contains("[redacted]"),
        "the shape is scrubbed: {stored}"
    );
    assert!(
        stored.contains("\"attempts\":3"),
        "harmless detail stays: {stored}"
    );

    drop(connection);
    std::fs::remove_dir_all(&data_dir).unwrap();
}

#[test]
fn invalid_payloads_answer_the_host_sentences() {
    let data_dir = temp_data_dir("notif-refusals");
    let host = Host::new();
    let mut state = common::signed_in_state();

    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "not dotted")
            .with("title", "x"),
    ));
    assert_eq!(
        error,
        "kind must be category.thing - ascii letters, digits, underscores - up to 64 characters."
    );

    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "update.available")
            .with("level", "loud")
            .with("title", "x"),
    ));
    assert_eq!(error, "level must be info, warn or error.");

    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.emit")
            .with("kind", "update.available")
            .with("title", ""),
    ));
    assert_eq!(error, "title must be a non-empty string under 200 bytes.");

    let error = refusal(dispatch::handle(
        &host,
        &data_dir,
        &mut state,
        &request("notifications.mark-read"),
    ));
    assert_eq!(
        error,
        "pass notificationId to mark one notification, or all: true to mark the inbox read."
    );

    // Refusals write nothing.
    assert_eq!(crate_notifications_unread(&data_dir), 0);

    std::fs::remove_dir_all(&data_dir).unwrap();
}

/// Account scope: a member's inbox holds only its own rows —
/// another member neither lists nor marks them, dedupe is per
/// account, and the status count is the caller's own.
#[test]
fn a_members_inbox_holds_only_its_own_rows() {
    use openbutler_daemon::auth::UserStore;
    use openbutler_daemon::dispatch::DispatchState;

    let data_dir = temp_data_dir("notif-scope");
    let host = Host::new();
    UserStore::new(&data_dir)
        .create("owner", "correct horse battery")
        .unwrap();
    let connection = rusqlite::Connection::open(data_dir.join("openbutler.db")).unwrap();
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
    drop(connection);

    let member = |user_id: &str| {
        let mut state = DispatchState::new();
        state.set_remote(true);
        state.set_user(user_id);
        let (role, capabilities) = UserStore::new(&data_dir)
            .role_and_capabilities(user_id)
            .unwrap();
        state.set_role(&role);
        state.set_capabilities(capabilities);
        state
    };
    let emit = |state: &mut DispatchState, title: &str| {
        answer(dispatch::handle(
            &host,
            &data_dir,
            state,
            &request("notifications.emit")
                .with("kind", "schedule.done")
                .with("title", title)
                .with("dedupeKey", "shared-key"),
        ))
    };

    let mut a = member("usr-MEMBER-A01");
    let a_row = emit(&mut a, "alice row");
    assert_eq!(a_row["deduped"], false);

    let mut b = member("usr-MEMBER-B01");
    let listed = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut b,
        &request("notifications.list"),
    ));
    assert_eq!(listed["unread"], 0, "B's inbox starts empty: {listed}");
    assert_eq!(listed["notifications"].as_array().unwrap().len(), 0);

    // The same dedupe key under B is B's own row, not a squat.
    let b_row = emit(&mut b, "bob row");
    assert_eq!(b_row["deduped"], false);

    // Mark-all by B touches only B's row.
    let marked = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut b,
        &request("notifications.mark-read").with("all", true),
    ));
    assert_eq!(marked["marked"], 1);
    assert_eq!(
        openbutler_daemon::notifications::unread_count(&data_dir, Some("usr-MEMBER-A01")),
        1,
        "A's row is untouched"
    );

    // The admin (unrestricted) still sees the whole inbox.
    let mut admin = common::signed_in_state();
    let listed = answer(dispatch::handle(
        &host,
        &data_dir,
        &mut admin,
        &request("notifications.list"),
    ));
    assert_eq!(listed["notifications"].as_array().unwrap().len(), 2);

    std::fs::remove_dir_all(&data_dir).unwrap();
}
