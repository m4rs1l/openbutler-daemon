//! The account surface over dispatch: the store's decisions (a taken
//! username, the requester's own account, the last admin standing) arrive
//! as the host's own sentence, `user.list` carries no verifiers, and every
//! mutating arm records the account that asked in the audit chain.
//!
//! Fail-before: with the five arms absent from `route()`, the catalog
//! carried `user.*` while the dispatch matched nothing, so each call
//! answered `Unknown IPC action` and the account table was unreachable
//! over the wire.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{admit_as_admin, bound_state, temp_data_dir};
use openbutler_daemon::auth::{SessionStore, UserStore};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn call(
    host: &Host,
    dir: &Path,
    state: &mut DispatchState,
    action: &str,
    payload: Value,
) -> DaemonResponse {
    let mut request = DaemonRequest::new("r1", action);
    if let Value::Object(fields) = payload {
        request.payload = fields;
    }
    dispatch::handle(host, dir, state, &request)
}

fn error_of(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        DaemonResponse::Success { result, .. } => panic!("expected a refusal, got: {result}"),
    }
}

/// A signed-in admin connection: role and keys through the real loader
/// (the gate sees the same state admission hands it).
fn admin_state(_dir: &Path, user_id: &str) -> DispatchState {
    let mut state = bound_state();
    admit_as_admin(&mut state);
    state.set_user(user_id);
    state
}

/// The bootstrap admin row and its id, signed in with the real verifier.
fn bootstrap(dir: &Path) -> String {
    let store = UserStore::new(dir);
    store
        .create("owner", "correct horse battery")
        .expect("the admin row");
    store
        .verify("owner", "correct horse battery")
        .unwrap()
        .expect("the admin account")
}

/// A member row straight into the store (the refusal test cares about the
/// role, not about signing in; `user.add` covers the real path).
fn insert_member(dir: &Path, id: &str, username: &str) {
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    connection
        .execute(
            "INSERT INTO users
             (id, username, password_hash, role, enabled, created_at, updated_at)
             VALUES (?1, ?2, 'placeholder-not-a-verifier', 'member', 1,
                     '2026-12-02T00:00:00.000Z', '2026-12-02T00:00:00.000Z')",
            rusqlite::params![id, username],
        )
        .unwrap();
    drop(connection);
}

#[test]
fn an_account_added_over_the_wire_enters_the_directory_without_its_verifier() {
    let dir = temp_data_dir("users-add");
    let admin_id = bootstrap(&dir);
    let host = Host::new();
    let mut state = admin_state(&dir, &admin_id);

    let response = call(
        &host,
        &dir,
        &mut state,
        "user.add",
        json!({
            "username": "guest",
            "password": "long enough secret",
            "role": "member",
        }),
    );
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the admin adds an account");
    };
    assert!(result["id"].as_str().unwrap().starts_with("usr-"));
    assert_eq!(result["role"], "member");
    assert_eq!(
        result["lines"][0]["text"],
        "Account guest added with the member role."
    );

    // The directory carries both accounts and no verifier field at all.
    let mut state = admin_state(&dir, &admin_id);
    let response = call(&host, &dir, &mut state, "user.list", json!({}));
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the admin reads the directory");
    };
    let users = result["users"].as_array().unwrap();
    assert_eq!(users.len(), 2);
    let guest = users
        .iter()
        .find(|row| row["username"] == "guest")
        .expect("the new row");
    assert_eq!(guest["role"], "member");
    assert_eq!(guest["enabled"], true);
    assert!(guest["createdAt"].is_string());
    for row in users {
        assert!(
            row.get("passwordHash").is_none() && row.get("password_hash").is_none(),
            "verifiers never leave the store: {row}"
        );
    }
    // The screen the client prints by default: a count header and one
    // row per account - the terminal never encodes the JSON itself.
    let lines = result["lines"]
        .as_array()
        .expect("the host composes a screen");
    let texts: Vec<&str> = lines
        .iter()
        .map(|line| line["text"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(texts[0], "accounts:  2");
    assert!(
        texts
            .iter()
            .any(|text| text.contains("guest") && text.contains("member")),
        "the guest row is on the screen: {texts:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_taken_username_hears_the_stores_sentence() {
    let dir = temp_data_dir("users-taken");
    let admin_id = bootstrap(&dir);
    let host = Host::new();

    let payload = json!({
        "username": "guest",
        "password": "long enough secret",
        "role": "member",
    });
    let mut state = admin_state(&dir, &admin_id);
    call(&host, &dir, &mut state, "user.add", payload.clone());
    let mut state = admin_state(&dir, &admin_id);
    let error = error_of(call(&host, &dir, &mut state, "user.add", payload));
    assert_eq!(error, "That username is already taken.");

    // The refusal is evidence too: failed, keyed to the account that asked.
    // The chain answers newest first, so the first record is the refusal.
    let mut state = admin_state(&dir, &admin_id);
    let response = call(&host, &dir, &mut state, "audit.query", json!({}));
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the admin reads the chain");
    };
    let records = result["records"].as_array().unwrap();
    assert_eq!(records.len(), 2, "both attempts are on record");
    let refusal = records.first().unwrap();
    assert_eq!(refusal["event"], "audit.user_added");
    assert_eq!(refusal["result"], "failed");
    assert_eq!(refusal["target"], "guest");
    assert_eq!(refusal["user"], admin_id);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_role_outside_the_two_the_store_defines_is_refused() {
    let dir = temp_data_dir("users-role");
    let admin_id = bootstrap(&dir);
    let host = Host::new();

    let mut state = admin_state(&dir, &admin_id);
    let error = error_of(call(
        &host,
        &dir,
        &mut state,
        "user.add",
        json!({
            "username": "guest",
            "password": "long enough secret",
            "role": "superuser",
        }),
    ));
    assert_eq!(error, "Role must be admin or member.");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_requester_cannot_remove_its_own_account() {
    let dir = temp_data_dir("users-self");
    let admin_id = bootstrap(&dir);
    let host = Host::new();

    // The requester comes from the connection, never the payload: the
    // own-account refusal cannot be aimed at anyone else.
    let mut state = admin_state(&dir, &admin_id);
    let error = error_of(call(
        &host,
        &dir,
        &mut state,
        "user.remove",
        json!({ "username": "owner" }),
    ));
    assert_eq!(error, "You cannot remove your own account.");

    // The account still stands.
    let users = UserStore::new(&dir).list().unwrap();
    assert_eq!(users.len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_takes_the_account_tree_with_it() {
    let dir = temp_data_dir("users-remove-tree");
    let admin_id = bootstrap(&dir);
    let host = Host::new();

    let mut state = admin_state(&dir, &admin_id);
    call(
        &host,
        &dir,
        &mut state,
        "user.add",
        json!({
            "username": "guest",
            "password": "long enough secret",
            "role": "member",
        }),
    );
    let guest_id = UserStore::new(&dir).id_of("guest").unwrap();
    // The account's tree as `ensure_account` would have made it.
    let tree = openbutler_daemon::sandbox::lifecycle::account_tree(&dir).join(&guest_id);
    std::fs::create_dir_all(&tree).expect("the tree");
    std::fs::write(tree.join("keep.txt"), "workspace data").expect("a file in it");

    // The remove goes through the handler, not the lifecycle function
    // directly: the wiring is what silently lost the cleanup before
    // (the account id was read after the delete, so it never arrived).
    let mut state = admin_state(&dir, &admin_id);
    let response = call(
        &host,
        &dir,
        &mut state,
        "user.remove",
        json!({ "username": "guest" }),
    );
    assert!(
        matches!(response, DaemonResponse::Success { .. }),
        "{response:?}"
    );
    assert!(!tree.exists(), "the account tree goes with the account");
    assert!(
        UserStore::new(&dir).id_of("guest").is_err(),
        "and the account row is gone"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_account_answers_no_such_user() {
    let dir = temp_data_dir("users-unknown");
    let admin_id = bootstrap(&dir);
    let host = Host::new();

    let mut state = admin_state(&dir, &admin_id);
    let error = error_of(call(
        &host,
        &dir,
        &mut state,
        "user.remove",
        json!({ "username": "nobody" }),
    ));
    assert_eq!(error, "No such user.");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_last_admin_survives_a_disable() {
    let dir = temp_data_dir("users-lastadmin");
    let admin_id = bootstrap(&dir);
    let host = Host::new();

    let mut state = admin_state(&dir, &admin_id);
    let error = error_of(call(
        &host,
        &dir,
        &mut state,
        "user.disable",
        json!({ "username": "owner" }),
    ));
    assert_eq!(error, "The last admin account cannot be disabled.");

    // The single admin is still enabled.
    let users = UserStore::new(&dir).list().unwrap();
    assert_eq!(users.len(), 1);
    assert!(users[0].enabled, "the refusal left the admin standing");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disabling_a_second_account_revokes_its_sessions_and_reenable_does_not_resurrect_them() {
    let dir = temp_data_dir("users-disable");
    let admin_id = bootstrap(&dir);
    insert_member(&dir, "usr-MEMBER0001", "guest");
    let sessions = SessionStore::new(&dir);
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let issued = sessions
        .mint("usr-MEMBER0001", "laptop", now)
        .expect("a session to revoke");
    let host = Host::new();

    let mut state = admin_state(&dir, &admin_id);
    let response = call(
        &host,
        &dir,
        &mut state,
        "user.disable",
        json!({ "username": "guest" }),
    );
    let DaemonResponse::Success { .. } = response else {
        panic!("a second admin disables the member");
    };

    // Disable is a sign-off: the live credential rows are revoked in
    // the same transaction (the audit chain, not the session rows,
    // is the history), and the token verifies nowhere.
    let kept = sessions
        .list_for_user("usr-MEMBER0001", now)
        .expect("the rows stay readable");
    assert_eq!(kept.len(), 0, "disable revokes the account's sessions");
    assert!(
        sessions.verify(&issued.token, now).unwrap().is_none(),
        "a disabled account's session is dead"
    );
    let users = UserStore::new(&dir).list().unwrap();
    let guest = users
        .iter()
        .find(|row| row.username == "guest")
        .expect("the row was kept");
    assert!(!guest.enabled);

    // Re-enabling signs the account back in fresh: the pre-disable
    // token stays dead instead of resurrecting with the account.
    let mut state = admin_state(&dir, &admin_id);
    let response = call(
        &host,
        &dir,
        &mut state,
        "user.enable",
        json!({ "username": "guest" }),
    );
    let DaemonResponse::Success { .. } = response else {
        panic!("the admin re-enables the member");
    };
    assert!(
        sessions.verify(&issued.token, now).unwrap().is_none(),
        "a pre-disable token must not resurrect on re-enable"
    );

    // The chain carries the account that asked.
    let mut state = admin_state(&dir, &admin_id);
    let response = call(&host, &dir, &mut state, "audit.query", json!({}));
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the admin reads the chain");
    };
    let records = result["records"].as_array().unwrap();
    assert_eq!(records[0]["event"], "audit.user_enabled");
    assert_eq!(records[1]["event"], "audit.user_disabled");
    assert_eq!(records[1]["result"], "ok");
    assert_eq!(records[1]["target"], "guest");
    assert_eq!(records[1]["user"], admin_id);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_member_is_refused_the_account_surface() {
    let dir = temp_data_dir("users-member");
    let _admin_id = bootstrap(&dir);
    insert_member(&dir, "usr-MEMBER0001", "guest");
    let host = Host::new();

    let (role, capabilities) = UserStore::new(&dir)
        .role_and_capabilities("usr-MEMBER0001")
        .expect("the loader answers");
    assert_eq!(role, "member");
    let mut member = bound_state();
    member.set_remote(true);
    member.set_user("usr-MEMBER0001");
    member.set_role(&role);
    member.set_capabilities(capabilities);

    let error = error_of(call(&host, &dir, &mut member, "user.list", json!({})));
    assert_eq!(error, "Permission denied.");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The store's own password ceiling: sign-in refuses anything past the
/// protocol cap, so every write path must refuse it too — an account
/// that can never sign in must not become creatable.
#[test]
fn every_password_write_path_enforces_the_upper_bound() {
    let dir = temp_data_dir("password-ceiling");
    let store = UserStore::new(&dir);
    let too_long = "x".repeat(openbutler_protocol::constants::MAX_PASSWORD_LENGTH + 1);
    let ceiling = "The password needs at most 1024 characters.";

    let error = store
        .create("owner", &too_long)
        .expect_err("create must refuse a password sign-in would reject");
    assert_eq!(error.to_string(), ceiling);

    store
        .create("owner", "correct horse battery")
        .expect("the real bootstrap");
    let error = store
        .add("member", &too_long, "member")
        .expect_err("add must refuse a password sign-in would reject");
    assert_eq!(error.to_string(), ceiling);

    let owner_id = store
        .verify("owner", "correct horse battery")
        .unwrap()
        .expect("the account id");
    let error = store
        .change_password(&owner_id, "correct horse battery", &too_long)
        .expect_err("change_password must refuse a password sign-in would reject");
    assert_eq!(error.to_string(), ceiling);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `remove` keeps a live admin on the host: with one enabled admin and
/// one disabled, taking the enabled one away would leave no account
/// that can sign in as admin.
#[test]
fn removing_the_last_enabled_admin_is_refused_when_a_disabled_admin_exists() {
    let dir = temp_data_dir("last-enabled-admin");
    let store = UserStore::new(&dir);
    store
        .create("owner", "correct horse battery")
        .expect("the bootstrap");
    store
        .add("second", "another adequately long password", "admin")
        .expect("a second admin");
    let second_id = store
        .verify("second", "another adequately long password")
        .unwrap()
        .expect("the second account");
    store
        .disable("second")
        .expect("two enabled admins, so this passes");

    let error = store
        .remove(&second_id, "owner")
        .expect_err("the last enabled admin must survive");
    assert_eq!(
        error.to_string(),
        "The last admin account cannot be removed."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A connection with no account cannot change "its own" password: the
/// machine identity reaches the action through the local admin set, but
/// there is no row to prove against - the refusal names the sign-in
/// instead of leaking the store's no-rows error.
#[test]
fn a_password_change_without_an_account_refuses_with_the_sign_in_sentence() {
    let dir = temp_data_dir("users-passwd-anon");
    bootstrap(&dir);
    let host = Host::new();
    let mut state = DispatchState::new();
    state.trust_machine_identity();

    let answer = call(
        &host,
        &dir,
        &mut state,
        "user.passwd",
        json!({ "current": "whatever", "next": "a brand new password" }),
    );
    let DaemonResponse::Failure { error, .. } = answer else {
        panic!("an anonymous password change must be refused: {answer:?}");
    };
    assert_eq!(
        error,
        "Local admin holds no account; sign in first: openbutler login <username>."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `user.passwd` changes the caller's row and revokes that account's
/// device sessions — and nobody else's. The wrong old password changes
/// nothing.
#[test]
fn a_password_change_touches_only_the_caller_and_its_sessions() {
    let dir = temp_data_dir("users-passwd");
    let admin_id = bootstrap(&dir);
    let host = Host::new();
    let mut state = admin_state(&dir, &admin_id);

    // A second account with its own live session, minted through the store.
    let store = UserStore::new(&dir);
    let member_id = store
        .add("guest", "guest long password", "member")
        .expect("the member row")
        .id;
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let sessions = SessionStore::new(&dir);
    let member_session = sessions.mint(&member_id, "laptop", now).expect("mint");
    let admin_session = sessions.mint(&admin_id, "desktop", now).expect("mint");

    let wrong = call(
        &host,
        &dir,
        &mut state,
        "user.passwd",
        json!({ "current": "not it", "next": "a brand new password" }),
    );
    assert!(
        matches!(wrong, DaemonResponse::Failure { .. }),
        "the old password must be proven"
    );
    assert!(
        sessions
            .verify(&member_session.token, now)
            .unwrap()
            .is_some()
    );
    assert!(
        sessions
            .verify(&admin_session.token, now)
            .unwrap()
            .is_some()
    );

    let ok = call(
        &host,
        &dir,
        &mut state,
        "user.passwd",
        json!({ "current": "correct horse battery", "next": "a brand new password" }),
    );
    let DaemonResponse::Success { result, .. } = ok else {
        panic!("the current password changes the caller's password: {ok:?}");
    };
    assert!(
        result["lines"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Password changed"),
        "the host composes the sentence: {}",
        result["lines"][0]["text"]
    );
    // The caller's old session died with the old credential...
    assert!(
        sessions
            .verify(&admin_session.token, now)
            .unwrap()
            .is_none(),
        "the caller's sessions are revoked"
    );
    // ...and the other account never noticed.
    assert!(
        sessions
            .verify(&member_session.token, now)
            .unwrap()
            .is_some(),
        "another account's sessions survive"
    );
    // The new password is what sign-in accepts now.
    assert!(
        store
            .verify("owner", "a brand new password")
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .verify("owner", "correct horse battery")
            .unwrap()
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
