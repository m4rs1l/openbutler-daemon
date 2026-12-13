//! Ownership scoping on the session read surface: a member reaches only
//! the sessions `session_owners` stamps with its own id, an unowned
//! session belongs to nobody (fail closed), and the acting admin keeps
//! the whole machine's list.
//!
//! Fail-before: with no scope filter in `route()`, every admitted remote
//! account read the machine's full picker and could load and attach any
//! chat by id — multi-account privacy rested on trust alone.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{bound_state, pretty_session, session_id, temp_data_dir, with_binding, write_session};
use openbutler_daemon::WorkspaceStore;
use openbutler_daemon::auth::UserStore;
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::json;

/// The refusal a member hears for a session it does not own.
const NOT_YOURS: &str = "That session belongs to another account.";

/// The fixture: the bootstrap admin, one session the member owns (a
/// stamped `session_owners` row) and one nobody owns, both on disk.
fn fixture(dir: &Path) -> (String, String, String) {
    let store = UserStore::new(dir);
    store
        .create("owner", "correct horse battery")
        .expect("the admin row");
    let admin_id = store
        .verify("owner", "correct horse battery")
        .unwrap()
        .expect("the admin account");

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

    let own = session_id(1);
    let theirs = session_id(2);
    write_session(dir, &own, &pretty_session(&own, None, "member chat", true));
    write_session(
        dir,
        &theirs,
        &pretty_session(&theirs, None, "pipe chat", true),
    );
    connection
        .execute(
            "INSERT INTO session_owners (session_id, user_id, created_at_ms)
             VALUES (?1, 'usr-MEMBER0001', 0)",
            [&own],
        )
        .unwrap();
    drop(connection);

    (admin_id, own, theirs)
}

/// A signed-in connection carrying role and keys through the real loader,
/// unattached — the host-wide picker is what this test puts under scope.
fn signed_in(dir: &Path, user_id: &str) -> DispatchState {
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

/// The same connection, attached: `session.load` passes the binding gate
/// before any scope rule can answer, so the load path under test must be
/// bound like a real client that opened a workspace first.
fn bound_signed_in(dir: &Path, user_id: &str) -> DispatchState {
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

fn handle(host: &Host, dir: &Path, state: &mut DispatchState, action: &str) -> DaemonResponse {
    dispatch::handle(host, dir, state, &DaemonRequest::new("r1", action))
}

fn listed_ids(result: &serde_json::Value) -> Vec<String> {
    result["sessions"]
        .as_array()
        .expect("the answer carries rows")
        .iter()
        .map(|row| row["id"].as_str().expect("an id").to_owned())
        .collect()
}

#[test]
fn a_member_lists_only_the_sessions_it_owns() {
    let dir = temp_data_dir("scope-list");
    let (_admin_id, own, theirs) = fixture(&dir);
    let host = Host::new();

    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let response = handle(&host, &dir, &mut state, "session.list");
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the member lists the picker");
    };
    let ids = listed_ids(&result);
    assert!(
        ids.contains(&own),
        "the member sees its own session: {ids:?}"
    );
    assert!(
        !ids.contains(&theirs),
        "the member must not see a session it does not own: {ids:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_member_cannot_load_or_attach_a_session_it_does_not_own() {
    let dir = temp_data_dir("scope-attach");
    let (_admin_id, own, theirs) = fixture(&dir);
    let host = Host::new();

    // load: the id is real and readable — only the scope refuses it.
    let mut state = bound_signed_in(&dir, "usr-MEMBER0001");
    let request = with_binding(
        &state,
        DaemonRequest::new("r1", "session.load").with("sessionId", json!(theirs)),
    );
    let response = dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("the member must not load a foreign session");
    };
    assert_eq!(error, NOT_YOURS);

    // attach: same rule on the chat path.
    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let request = DaemonRequest::new("r1", "attach").with("chatSessionId", json!(theirs));
    let response = dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("the member must not attach a foreign session");
    };
    assert_eq!(error, NOT_YOURS);

    // The member still reaches its own session over both paths.
    let mut state = bound_signed_in(&dir, "usr-MEMBER0001");
    let request = with_binding(
        &state,
        DaemonRequest::new("r1", "session.load").with("sessionId", json!(own)),
    );
    let response = dispatch::handle(&host, &dir, &mut state, &request);
    match response {
        DaemonResponse::Success { .. } => {}
        DaemonResponse::Failure { error, .. } => {
            panic!("the member must load its own session: {error}")
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The attach answer carries the picker too: `session.list` is scoped,
/// so the same rows must not ride along unscoped in `savedSessions`.
#[test]
fn a_member_attaches_with_only_its_own_picker() {
    let dir = temp_data_dir("scope-attach-picker");
    let (_admin_id, own, theirs) = fixture(&dir);
    let host = Host::new();

    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let request = DaemonRequest::new("r1", "attach").with("chatSessionId", json!(own));
    let response = dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the member attaches its own session");
    };
    let saved: Vec<String> = result["savedSessions"]
        .as_array()
        .expect("the answer carries the picker")
        .iter()
        .map(|row| row["id"].as_str().expect("an id").to_owned())
        .collect();
    assert!(
        saved.contains(&own),
        "the member keeps its own session: {saved:?}"
    );
    assert!(
        !saved.contains(&theirs),
        "a foreign session must not ride the attach answer: {saved:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The schedule ladder opens the schedule's persistent session; a
/// member that cannot manage schedules must not reach that conversation.
#[test]
fn a_member_cannot_attach_a_schedule_session() {
    let dir = temp_data_dir("scope-sched");
    fixture(&dir);
    let workspace = temp_data_dir("scope-sched-ws");
    std::fs::create_dir_all(&workspace).unwrap();
    openbutler_daemon::state::schedules::save(
        &dir,
        &[openbutler_daemon::state::schedules::ScheduleState {
            id: "sched-1".to_owned(),
            name: "Scoped schedule".to_owned(),
            enabled: true,
            workspace_root: workspace.to_string_lossy().into_owned(),
            origin_session_id: String::new(),
            instruction: "Report the result.".to_owned(),
            provider_id: None,
            model_id: None,
            trigger: openbutler_daemon::state::schedules::ScheduleTrigger {
                adapter: "interval".to_owned(),
                options: json!({ "everySeconds": 3600 }),
            },
        }],
    )
    .expect("schedule store write");
    let host = Host::new();

    let mut state = signed_in(&dir, "usr-MEMBER0001");
    let request = DaemonRequest::new("r1", "attach")
        .with("scheduleId", json!("sched-1"))
        .with("workspaceRoot", json!(workspace.to_string_lossy()));
    let response = dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("the member must not attach a schedule session");
    };
    assert_eq!(error, NOT_YOURS);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_admin_keeps_the_whole_picker() {
    let dir = temp_data_dir("scope-admin");
    let (admin_id, own, theirs) = fixture(&dir);
    let host = Host::new();

    let mut state = signed_in(&dir, &admin_id);
    let response = handle(&host, &dir, &mut state, "session.list");
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the admin lists the picker");
    };
    let ids = listed_ids(&result);
    assert!(
        ids.contains(&own) && ids.contains(&theirs),
        "the admin sees every session: {ids:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_member_never_sees_another_accounts_records() {
    let dir = temp_data_dir("scope-workspace-records");
    let (_admin, own_a, _theirs) = fixture(&dir);

    // A second member with a session of its own.
    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    connection
        .execute(
            "INSERT INTO users
             (id, username, password_hash, role, enabled, created_at, updated_at)
             VALUES ('usr-MEMBER0002', 'guest2', 'placeholder-not-a-verifier', 'member', 1,
                     '2026-12-02T00:00:00.000Z', '2026-12-02T00:00:00.000Z')",
            [],
        )
        .unwrap();
    let root_b = temp_data_dir("scope-ws-b");
    std::fs::create_dir_all(&root_b).unwrap();
    let own_b = session_id(3);
    write_session(
        &dir,
        &own_b,
        &pretty_session(
            &own_b,
            Some(&root_b.display().to_string()),
            "member b chat",
            true,
        ),
    );
    connection
        .execute(
            "INSERT INTO session_owners (session_id, user_id, created_at_ms)
             VALUES (?1, 'usr-MEMBER0002', 0)",
            [&own_b],
        )
        .unwrap();
    drop(connection);

    let host = Host::new();
    // Each member's session carries its own chosen directory: the
    // record exists per owner, and the isolation is what this pins.
    let root_a = temp_data_dir("scope-ws-a");
    std::fs::create_dir_all(&root_a).unwrap();
    write_session(
        &dir,
        &own_a,
        &pretty_session(
            &own_a,
            Some(&root_a.display().to_string()),
            "member a chat",
            true,
        ),
    );
    let attach = |state: &mut DispatchState, chat: &str| -> String {
        let response = dispatch::handle(
            &host,
            &dir,
            state,
            &DaemonRequest::new("r1", "attach").with("chatSessionId", json!(chat)),
        );
        match response {
            DaemonResponse::Success { result, .. } => result["workspace"]["id"]
                .as_str()
                .expect("workspace view on the answer")
                .to_owned(),
            other => panic!("attach must succeed: {other:?}"),
        }
    };
    let id_a = attach(&mut signed_in(&dir, "usr-MEMBER0001"), &own_a);
    let id_b = attach(&mut signed_in(&dir, "usr-MEMBER0002"), &own_b);
    assert_ne!(id_a, id_b, "one record per owner and root");

    let store = WorkspaceStore::new(&dir);
    let list_a = store.list_for_owner("usr-MEMBER0001").expect("list a");
    let list_b = store.list_for_owner("usr-MEMBER0002").expect("list b");
    assert!(
        list_a.iter().any(|record| record.id == id_a)
            && !list_a.iter().any(|record| record.id == id_b),
        "member A never sees member B's record"
    );
    assert!(
        list_b.iter().any(|record| record.id == id_b)
            && !list_b.iter().any(|record| record.id == id_a),
        "member B never sees member A's record"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A member signed in on the local pipe door: user and member keys
/// loaded, but the connection never marked remote. Ownership is an
/// identity fact, not a door fact — the scope must be the same.
fn pipe_signed_in(dir: &Path, user_id: &str) -> DispatchState {
    let mut state = DispatchState::new();
    state.set_user(user_id);
    let (role, capabilities) = UserStore::new(dir)
        .role_and_capabilities(user_id)
        .expect("the store answers");
    state.set_role(&role);
    state.set_capabilities(capabilities);
    state
}

#[test]
fn a_pipe_signed_in_member_lists_only_its_own_sessions() {
    let dir = temp_data_dir("scope-pipe-list");
    let (_admin_id, own, theirs) = fixture(&dir);
    let host = Host::new();

    let mut state = pipe_signed_in(&dir, "usr-MEMBER0001");
    let response = handle(&host, &dir, &mut state, "session.list");
    let DaemonResponse::Success { result, .. } = response else {
        panic!("the pipe member lists the picker");
    };
    let ids = listed_ids(&result);
    assert!(ids.contains(&own), "own session listed: {ids:?}");
    assert!(
        !ids.contains(&theirs),
        "the pipe door must not widen the member's scope: {ids:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_pipe_signed_in_member_cannot_load_a_foreign_session() {
    let dir = temp_data_dir("scope-pipe-load");
    let (_admin_id, _own, theirs) = fixture(&dir);
    let host = Host::new();

    let mut state = bound_signed_in(&dir, "usr-MEMBER0001");
    state.set_remote(false);
    let mut request = DaemonRequest::new("r1", "session.load");
    request = request.with("sessionId", json!(theirs));
    request = with_binding(&state, request);
    let response = dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("the pipe member must not load a foreign session");
    };
    assert_eq!(error, NOT_YOURS);

    let _ = std::fs::remove_dir_all(&dir);
}
