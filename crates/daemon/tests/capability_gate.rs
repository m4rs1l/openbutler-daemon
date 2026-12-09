//! The dispatch capability gate: every connection - the remote doors and
//! the host pipe alike - runs only the actions its keys carry, an unknown
//! account is denied everything (fail closed), and the pipe's machine
//! identity holds the local admin set: maintenance answers, agent work
//! needs a signed-in account.
//!
//! Fail-before: before the gate, `route()` resolved identity (exposure,
//! view-only) but never the role, so any admitted remote session could run
//! every catalogued action.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};

fn request(action: &str) -> DaemonRequest {
    DaemonRequest::new("g-1", action)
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
    let mut state = bound_state();
    state.set_remote(true);
    state.set_user(user_id);
    let (role, capabilities) = UserStore::new(dir)
        .role_and_capabilities(user_id)
        .expect("the store answers");
    state.set_role(&role);
    state.set_capabilities(capabilities);
    state
}

/// A member row straight into the store (the gate tests care about the
/// role, not about signing in; `user.add` covers the real path).
fn insert_member(dir: &std::path::Path, id: &str, username: &str) {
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
fn a_member_runs_the_read_surface_and_is_refused_the_manage_surface() {
    let dir = temp_data_dir("gate-member");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    insert_member(&dir, "usr-MEMBER0001", "guest");
    let host = Host::new();

    // The member's role carries status.read: the answer flows.
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    match dispatch::handle(&host, &dir, &mut state, &request("status")) {
        DaemonResponse::Success { .. } => {}
        DaemonResponse::Failure { error, .. } => {
            panic!("a member may read status, got: {error}")
        }
    }

    // settings.setup needs settings.manage — the host's own sentence.
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("settings.setup"),
    ));
    assert_eq!(error, "Permission denied.");

    // The member may not read the audit chain either (logs.read is not
    // in its five) — its own matrix line:
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("audit.query"),
    ));
    assert_eq!(error, "Permission denied.");

    // The refusal itself is evidence, keyed to the account that asked —
    // read back through an admin connection (the owner's own surface).
    let admin_id = UserStore::new(&dir)
        .verify("owner", "correct horse battery")
        .unwrap()
        .expect("the admin account");
    let mut admin = signed_in(&dir, &admin_id);
    let result = dispatch::handle(&host, &dir, &mut admin, &request("audit.query"));
    let DaemonResponse::Success { result, .. } = result else {
        panic!("audit.query answers for the admin");
    };
    let records = result["records"].as_array().unwrap();
    assert_eq!(records[0]["user"], "usr-MEMBER0001");
    assert_eq!(records[0]["code"], "capability");
    // Default answers newest first; ask for the old end so the first
    // refusal in time order opens the answer.
    let result = dispatch::handle(
        &host,
        &dir,
        &mut admin,
        &request("audit.query").with("order", "oldest"),
    );
    let DaemonResponse::Success { result, .. } = result else {
        panic!("audit.query answers for the admin");
    };
    let records = result["records"].as_array().unwrap();
    assert_eq!(records[0]["target"], "settings.setup");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_remote_account_is_denied_everything() {
    // Admitted once (a token), but the account is gone or never loaded:
    // empty keys deny even the reads. Fail closed, never open.
    let dir = temp_data_dir("gate-unknown");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    let host = Host::new();

    let mut state = bound_state();
    state.set_remote(true);
    state.set_user("usr-GHOST00001");
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("status"),
    ));
    assert_eq!(
        error, "Permission denied.",
        "no role, no keys: every remote action denies"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_host_pipe_keeps_machine_authority() {
    // The pipe carries the machine's own identity: the local admin set,
    // loaded the way admission loads it. The gate speaks for it like
    // for any connection - a payload refusal from the arm itself is
    // the expected answer for an empty manage-surface call, never a
    // permission refusal.
    let dir = temp_data_dir("gate-pipe");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    let host = Host::new();

    let mut state = bound_state();
    state.trust_machine_identity();
    match dispatch::handle(&host, &dir, &mut state, &request("status")) {
        DaemonResponse::Success { .. } => {}
        DaemonResponse::Failure { error, .. } => {
            panic!("the pipe reads status, got: {error}")
        }
    }

    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut state,
        &request("settings.setup"),
    ));
    assert!(
        !error.starts_with("Permission denied"),
        "the gate never refuses the host pipe: {error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_carries_the_acting_accounts_capability_keys() {
    // The visibility contract: the host tells a client what its surface
    // may show, so "the option is not there" starts with this list.
    let dir = temp_data_dir("gate-status-caps");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("the admin row");
    insert_member(&dir, "usr-MEMBER0001", "guest");
    let host = Host::new();

    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let response = dispatch::handle(&host, &dir, &mut state, &request("status"));
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status answers for the member");
    };
    let mut caps: Vec<String> = result["capabilities"]
        .as_array()
        .expect("the key list rides along")
        .iter()
        .map(|value| value.as_str().expect("a key").to_owned())
        .collect();
    caps.sort();
    assert_eq!(
        caps,
        [
            "catalog.read",
            "notifications",
            "self",
            "sessions.read",
            "sessions.write",
            "status.read"
        ],
        "the member's approved set, sorted (identity included for sign-out)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Stop is capability-gated, not machine-gated: an admin may stop and
/// restart the host from wherever they ask, and a member hears the
/// ordinary capability refusal - the remote exposure carries the
/// action to this gate and no further.
#[test]
fn an_admin_may_restart_a_host_from_anywhere_and_a_member_may_not() {
    static SPAWN_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn record_spawn(_exe: &std::path::Path) -> Result<(), String> {
        SPAWN_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    let dir = temp_data_dir("stop-capability");
    let host = Host::new();

    // The admin: the restart flag reaches the arm, the replacement spawn
    // runs through the seam, and the answer is the ack.
    SPAWN_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
    let mut state = bound_state();
    common::admit_as_admin(&mut state);
    state.restart_spawn = Some(record_spawn);
    let mut restart = request("stop");
    restart
        .payload
        .insert("restart".to_owned(), serde_json::json!(true));
    let response = dispatch::handle(&host, &dir, &mut state, &restart);
    let openbutler_protocol::DaemonResponse::Success { result, .. } = response else {
        panic!("an admin's restart is an ack, got: {response:?}");
    };
    assert_eq!(result["stopping"], true);
    assert_eq!(
        SPAWN_CALLS.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the replacement was spawned once, through the seam"
    );

    // A member: the same ask from the same door is refused before the
    // arm, so nothing is announced and nothing spawns.
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    insert_member(&dir, "usr-MEMBER0001", "member");
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    state.restart_spawn = Some(record_spawn);
    let error = refusal(dispatch::handle(&host, &dir, &mut state, &request("stop")));
    assert_eq!(error, "Permission denied.");
    assert_eq!(
        SPAWN_CALLS.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a member's stop never reaches the spawn"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The host pipe's status reports the local admin keys the machine
/// identity holds: the setup is the gate's input now, and the screen -
/// an empty list there would tell the operator they hold nothing.
#[test]
fn the_pipe_status_reports_every_declared_key() {
    let dir = temp_data_dir("pipe-keys");
    let host = Host::new();
    let mut state = DispatchState::new();
    state.trust_machine_identity();

    let mut caps: Vec<String> = state.capabilities();
    caps.sort();
    let mut expected: Vec<String> = openbutler_protocol::Capability::MACHINE_ADMIN
        .iter()
        .map(|key| key.as_str().to_owned())
        .collect();
    expected.sort();
    assert_eq!(
        caps, expected,
        "the machine identity holds the local admin set"
    );

    let response = dispatch::handle(
        &host,
        &dir,
        &mut state,
        &openbutler_protocol::DaemonRequest::new("s1", "status"),
    );
    let openbutler_protocol::DaemonResponse::Success { result, .. } = response else {
        panic!("the pipe answers status");
    };
    let reported: Vec<String> = result["capabilities"]
        .as_array()
        .expect("the key list rides along")
        .iter()
        .map(|value| value.as_str().expect("a key").to_owned())
        .collect();
    assert_eq!(
        reported.len(),
        openbutler_protocol::Capability::MACHINE_ADMIN.len(),
        "status renders the local admin set, not an empty line"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The pipe is not outside the gate: the machine identity holds the
/// local admin set, so host and account maintenance answer on a
/// sessionless pipe while the account surface refuses with the
/// sign-in sentence - and a signed-in pipe runs it on the account's
/// keys.
#[test]
fn the_pipe_holds_the_local_admin_set_and_needs_an_account_for_agent_work() {
    let dir = temp_data_dir("pipe-admin");
    let owner = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("admin row and seeds");
    let host = Host::new();

    // Local admin work answers on a sessionless pipe.
    let mut state = bound_state();
    state.trust_machine_identity();
    match dispatch::handle(&host, &dir, &mut state, &request("user.list")) {
        DaemonResponse::Success { .. } => {}
        DaemonResponse::Failure { error, .. } => {
            panic!("local admin lists users, got: {error}")
        }
    }

    // The account surface refuses with the sign-in sentence.
    let mut agent = bound_state();
    agent.trust_machine_identity();
    let error = refusal(dispatch::handle(
        &host,
        &dir,
        &mut agent,
        &request("notifications.list"),
    ));
    assert_eq!(
        error,
        "Local admin holds no account; sign in first: openbutler login <username>."
    );

    // A signed-in pipe connection carries the account's keys and runs it.
    let mut signed = bound_state();
    signed.trust_machine_identity();
    signed.set_actor("ses-PIPE000001");
    signed.set_user(owner.id.clone());
    let (role, capabilities) = UserStore::new(&dir)
        .role_and_capabilities(&owner.id)
        .expect("the store answers");
    signed.set_role(&role);
    signed.set_capabilities(capabilities);
    match dispatch::handle(&host, &dir, &mut signed, &request("notifications.list")) {
        DaemonResponse::Success { .. } => {}
        DaemonResponse::Failure { error, .. } => {
            panic!("a signed-in pipe runs the session surface, got: {error}")
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}
