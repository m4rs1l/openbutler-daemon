//! `whoami`: the host states who the acting connection is. The account
//! and role on a remote door, the machine identity on the pipe, the
//! door itself, and the keys that connection holds. The client renders
//! the line; the flags add the rest.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::Value;

fn request() -> DaemonRequest {
    DaemonRequest::new("w-1", "whoami")
}

/// A signed-in connection for `user_id`: role and keys through the real
/// loader, exactly as admission loads them.
fn signed_in(dir: &std::path::Path, user_id: &str) -> DispatchState {
    let mut state = DispatchState::new();
    state.set_remote(true);
    state.set_user(user_id);
    let (role, capabilities) = UserStore::new(dir)
        .role_and_capabilities(user_id)
        .expect("the store answers");
    state.set_role(&role);
    state.set_capabilities(capabilities);
    state
}

fn answer(response: DaemonResponse) -> Value {
    match response {
        DaemonResponse::Success { result, .. } => result,
        DaemonResponse::Failure { error, .. } => panic!("expected success, got: {error}"),
    }
}

#[test]
fn a_member_hears_its_own_account_role_and_keys() {
    let dir = temp_data_dir("whoami-member");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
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

    let host = Host::new();
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let result = answer(dispatch::handle(&host, &dir, &mut state, &request()));

    // No roster entry on a direct dispatch: the raw id names the account.
    assert_eq!(result["line"], "usr-MEMBER0001 — member — via tcp");
    assert_eq!(result["user"], "usr-MEMBER0001");
    assert_eq!(result["role"], "member");
    assert_eq!(result["door"], "tcp");
    let keys: Vec<&str> = result["keys"]
        .as_array()
        .expect("keys array")
        .iter()
        .map(|key| key.as_str().expect("a key"))
        .collect();
    assert!(keys.contains(&"sessions.read"), "{keys:?}");
    assert!(
        !keys.contains(&"users.manage"),
        "the member's keys stay the member's: {keys:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_pipe_hears_the_machine_with_every_key() {
    let dir = temp_data_dir("whoami-pipe");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");

    let host = Host::new();
    let mut state = bound_state();
    // The pipe admission trusts the machine identity with the local
    // admin set - never the account surface.
    state.trust_machine_identity();
    let result = answer(dispatch::handle(&host, &dir, &mut state, &request()));

    assert_eq!(result["line"], "local admin — via pipe");
    assert_eq!(result["user"], "");
    assert_eq!(result["role"], "");
    assert_eq!(result["door"], "pipe");
    let keys = result["keys"].as_array().expect("keys array");
    assert_eq!(
        keys.len(),
        openbutler_protocol::Capability::MACHINE_ADMIN.len(),
        "the machine identity holds the local admin set: {keys:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A pipe connection that signed in is its account, not the machine:
/// `login` binds the connection, and whoami answers the identity
/// question ("who am I, what is my role") - whether the door is
/// remote belongs to `info`, not here.
#[test]
fn a_pipe_connection_with_a_session_hears_its_account() {
    let dir = temp_data_dir("whoami-pipe-session");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");

    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();
    // What the pipe's `login` admission leaves on the connection.
    state.set_actor("ses-PIPE000001");
    state.set_user("usr-OWNER00001");
    state.set_role("admin");
    let result = answer(dispatch::handle(&host, &dir, &mut state, &request()));

    assert_eq!(result["line"], "usr-OWNER00001 — admin — via pipe");
    assert_eq!(result["user"], "usr-OWNER00001");
    assert_eq!(result["role"], "admin");
    assert_eq!(result["door"], "pipe");

    let _ = std::fs::remove_dir_all(&dir);
}
