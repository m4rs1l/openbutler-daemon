//! The device session surface: `device.list` renders only the asking
//! account's own rows (the current one marked), `device.revoke` takes one
//! id the store proves the account owns, both refuse on the host pipe
//! (the machine identity signs in nowhere), and the session-scope
//! authority is the `sessions.any` key — never the role's name.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::temp_data_dir;
use openbutler_daemon::auth::{SessionStore, UserStore};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn request(action: &str) -> DaemonRequest {
    DaemonRequest::new("d-1", action)
}

fn success(response: DaemonResponse) -> Value {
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

/// A signed-in connection for `user_id`: role and keys through the real
/// loader, exactly as admission loads them.
fn signed_in(dir: &std::path::Path, user_id: &str) -> DispatchState {
    // Unattached, like every real CLI connection: no binding key, the
    // host-wide surface only.
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    state.set_remote(true);
    state.set_user(user_id);
    let (role, capabilities) = UserStore::new(dir)
        .role_and_capabilities(user_id)
        .expect("the store answers");
    state.set_role(&role);
    state.set_capabilities(capabilities);
    state
}

/// A member row straight into the store (the surface tests care about
/// ownership, not about signing in; `user.add` covers the real path).
fn insert_member(dir: &std::path::Path) {
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    connection
        .execute(
            "INSERT INTO users
             (id, username, password_hash, role, enabled, created_at, updated_at)
             VALUES ('usr-MEMBER0001', 'guest', 'placeholder-not-a-verifier', 'member', 1,
                     '2026-12-02T00:00:00.000Z', '2026-12-02T00:00:00.000Z')",
            [],
        )
        .unwrap();
    drop(connection);
}

/// A fixed mint stamp is impossible (sessions expire thirty days after
/// it), so tests mint at the live clock and assert the shape, not the
/// instant.
fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("millis fit")
}

/// The composed timestamp shape: `2026-12-06T00:33:00Z`.
fn assert_iso(value: &Value) {
    let text = value.as_str().expect("a timestamp string");
    assert_eq!(text.len(), 20, "not an instant: {text}");
    assert!(
        text.ends_with('Z') && text.contains('T'),
        "not an instant: {text}"
    );
}

#[test]
fn device_list_shows_only_this_accounts_rows_with_the_current_marker() {
    let dir = temp_data_dir("device-list");
    let admin = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    insert_member(&dir);

    let stamp = now_ms();
    let store = SessionStore::new(&dir);
    let mine = store
        .mint("usr-MEMBER0001", "ZXSMIND", stamp)
        .expect("my session");
    let theirs = store
        .mint(&admin.id, "MACBOOK", stamp + 1_000)
        .expect("the admin's session");

    let host = Host::new();
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    state.set_actor(&mine.id);
    let result = success(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("device.list"),
    ));

    // One row: mine, marked current — the admin's session never appears.
    let rows = result["sessions"].as_array().expect("sessions array");
    assert_eq!(rows.len(), 1, "only this account's rows: {rows:?}");
    assert_eq!(rows[0]["id"], mine.id.as_str());
    assert_eq!(rows[0]["device"], "ZXSMIND");
    assert_eq!(rows[0]["current"], true);
    assert_iso(&rows[0]["createdAt"]);
    assert_iso(&rows[0]["lastSeenAt"]);

    // The composed screen: padded header, one indented row, current marked.
    let lines: Vec<String> = result["lines"]
        .as_array()
        .expect("lines array")
        .iter()
        .map(|line| line["text"].as_str().expect("text").to_owned())
        .collect();
    assert_eq!(lines[0], "sessions:  1");
    assert!(
        lines[1].starts_with(&format!("  {} (ZXSMIND) — since ", mine.id)),
        "the row names this session: {}",
        lines[1]
    );
    assert!(
        lines[1].contains(", last seen "),
        "both stamps: {}",
        lines[1]
    );
    assert!(
        lines[1].ends_with(" (current)"),
        "the current marker: {}",
        lines[1]
    );
    let screen = lines.join("\n");
    assert!(
        !screen.contains(&theirs.id),
        "another account's session must not render: {screen}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn both_device_arms_refuse_on_the_host_pipe() {
    let dir = temp_data_dir("device-pipe");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    let host = Host::new();

    // The pipe is the machine, not an account: nothing to list.
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("device.list"),
    ));
    assert_eq!(
        error,
        "Local admin holds no account; sign in first: openbutler login <username>."
    );

    // ...and nothing of its own to revoke.
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let mut req = request("device.revoke");
    req.payload
        .insert("sessionId".to_owned(), json!("dev-ANY000001"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &req));
    assert_eq!(
        error,
        "Local admin holds no account; sign in first: openbutler login <username>."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The refusal is about the missing account, not about the door: a
/// pipe connection that signed in lists its own sessions the way a
/// remote one does.
#[test]
fn a_pipe_connection_with_an_account_lists_its_sessions() {
    let dir = temp_data_dir("device-pipe-session");
    let admin = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    let sessions = SessionStore::new(&dir);
    let issued = sessions
        .mint(&admin.id, "laptop", now_ms())
        .expect("a session to show");
    let host = Host::new();

    // What the pipe's `login` admission leaves on the connection.
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    state.set_actor(issued.id.clone());
    state.set_user(&admin.id);
    let (role, capabilities) = UserStore::new(&dir)
        .role_and_capabilities(&admin.id)
        .expect("the store answers");
    state.set_role(&role);
    state.set_capabilities(capabilities);

    let response = dispatch::handle(&host, &dir, &mut state, &request("device.list"));
    let DaemonResponse::Success { result, .. } = response else {
        panic!("a signed-in pipe connection lists its sessions");
    };
    let rows = result["sessions"].as_array().expect("the rows");
    assert_eq!(rows.len(), 1, "the account's own session: {rows:?}");
    assert_eq!(rows[0]["device"], "laptop");
    assert_eq!(rows[0]["current"], true, "the marker names this one");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn device_revoke_takes_its_own_session_and_refuses_the_rest() {
    let dir = temp_data_dir("device-revoke");
    let admin = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    insert_member(&dir);

    let store = SessionStore::new(&dir);
    let stamp = now_ms();
    let mine = store
        .mint("usr-MEMBER0001", "PHONE", stamp)
        .expect("my session");
    let theirs = store
        .mint(&admin.id, "MACBOOK", stamp + 1_000)
        .expect("the admin's session");

    let host = Host::new();

    // Another account's session: the house refusal, before any delete.
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let mut req = request("device.revoke");
    req.payload
        .insert("sessionId".to_owned(), json!(theirs.id.clone()));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &req));
    assert_eq!(error, "That session belongs to another account.");
    assert!(
        store
            .list_for_user(&admin.id, now_ms())
            .expect("the admin's rows")
            .iter()
            .any(|row| row.id == theirs.id),
        "a foreign refusal deletes nothing"
    );

    // An unknown id: its own sentence.
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let mut req = request("device.revoke");
    req.payload
        .insert("sessionId".to_owned(), json!("dev-NOSUCH0001"));
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &req));
    assert_eq!(error, "No such device session.");

    // The account's own session: revoked, and the line says so.
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let mut req = request("device.revoke");
    req.payload
        .insert("sessionId".to_owned(), json!(mine.id.clone()));
    let result = success(dispatch::handle(&host, &dir, &mut state, &req));
    assert_eq!(result["revoked"], true);
    assert_eq!(result["lines"][0]["text"], format!("{} revoked.", mine.id));
    assert!(
        store
            .list_for_user("usr-MEMBER0001", now_ms())
            .expect("my rows")
            .is_empty(),
        "the revoked session is gone"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_session_cap_counts_per_account_not_the_whole_table() {
    let dir = temp_data_dir("device-cap");
    let admin = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    insert_member(&dir);

    let store = SessionStore::new(&dir);
    let stamp = now_ms();
    // Fill this account to the cap.
    for index in 0..openbutler_protocol::constants::MAX_SESSIONS_PER_ACCOUNT {
        store
            .mint("usr-MEMBER0001", &format!("PHONE-{index}"), stamp)
            .expect("at the cap");
    }
    // The cap is this account's: its next mint is refused...
    assert!(
        store.mint("usr-MEMBER0001", "PHONE-EXTRA", stamp).is_err(),
        "the cap still holds for the account that filled it"
    );
    // ...while another account still signs in — a whole-table count
    // would refuse here and lock every other account out.
    store
        .mint(&admin.id, "MACBOOK", stamp)
        .expect("another account signs in");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_session_scope_follows_the_key_not_the_role_name() {
    let dir = temp_data_dir("scope-key");
    let admin = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");

    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    // Strip `sessions.any` from the admin bundle: the role still says
    // `admin`, so a name-based authority would still open the scope.
    connection
        .execute(
            "DELETE FROM role_capabilities WHERE role = 'admin' AND capability = 'sessions.any'",
            [],
        )
        .unwrap();
    // One saved chat on the machine, owned by nobody: a name-based admin
    // would list it, a key-scoped one never does.
    connection
        .execute(
            "INSERT INTO openbutler_sessions
             (session_id, workspace_root, project_json, title, preview, provider_id, model_id,
              has_user_message, created_at_ms, updated_at_ms, last_activity_at_ms,
              meta_json, conversation_json, conversation_archive_json)
             VALUES ('ses-SCOPE000001', NULL, NULL, 'Scope probe', '', 'probe', 'probe',
                     1, 1700000000000, 1700000000000, NULL, '{}', '[]', '[]')",
            [],
        )
        .unwrap();
    drop(connection);

    let host = Host::new();
    let mut state = signed_in(&dir, &admin.id);
    let result = success(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("session.list"),
    ));
    let rows = result["sessions"].as_array().expect("sessions array");
    assert!(
        rows.is_empty(),
        "without the key the scope holds, the role name opens nothing: {rows:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A disabled account keeps no valid session even when its session row
/// survived — the window between a disable's two writes must fail
/// closed at verification, not only at the delete.
#[test]
fn verification_fails_for_a_disabled_account_whose_session_row_survived() {
    let dir = temp_data_dir("device-disabled");
    let admin = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row");
    let store = SessionStore::new(&dir);
    let issued = store.mint(&admin.id, "PHONE", now_ms()).expect("session");

    // The partial state a crash between the two writes leaves behind.
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    connection
        .execute("UPDATE users SET enabled = 0 WHERE id = ?1", [&admin.id])
        .unwrap();
    drop(connection);

    let found = store
        .verify(&issued.token, now_ms())
        .expect("the store answers");
    assert!(
        found.is_none(),
        "a disabled account's token must not verify"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `revoke` answers for the id it was asked about: pruning expired
/// rows beside a miss must not read as a revoked session.
#[test]
fn revoke_answers_false_when_only_expired_rows_were_cleaned() {
    let dir = temp_data_dir("device-revoke-expired");
    let store = SessionStore::new(&dir);
    let stamp = now_ms();
    store
        .mint("usr-EXPIRED0001", "OLD-PHONE", stamp)
        .expect("a row to expire");

    // Past the row's thirty-day lifetime, so the cleanup clause matches.
    let later = stamp + 31 * 24 * 60 * 60 * 1000;
    let revoked = store
        .revoke("no-such-session", later)
        .expect("the store answers");
    assert!(!revoked, "only expired rows were cleaned");

    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM device_sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "the expired row is still cleaned up");

    let _ = std::fs::remove_dir_all(&dir);
}
