//! Scratch is the agent's junk drawer, never a workspace: a session
//! that names no directory carries no workspace root and stamps no
//! record (the turn resolves to the sandbox default), while the
//! scratch directories themselves stay per account, per date and per
//! session. The default-workspace setting is gone, and an old file
//! that still carries it loads and is cleaned on the next save.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{temp_data_dir, write_session};
use openbutler_daemon::dispatch::{DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

fn attach_request(id: &str, chat: &str) -> DaemonRequest {
    DaemonRequest::new(id, "attach")
        .with("clientKind", json!("terminal"))
        .with("chatSessionId", json!(chat))
}

fn attach(host: &Host, dir: &Path, state: &mut DispatchState, id: &str, chat: &str) -> Value {
    let request = attach_request(id, chat);
    match openbutler_daemon::dispatch::handle(host, dir, state, &request) {
        DaemonResponse::Success { result, .. } => result,
        other => panic!("expected success, got {other:?}"),
    }
}

fn seed(dir: &Path, id: &str, root: Option<&Path>) -> String {
    let mut body = json!({
        "version": 1,
        "id": id,
        "title": "Chat",
        "createdAt": "2026-11-28T08:00:00.000Z",
        "updatedAt": "2026-11-28T08:00:00.000Z",
        "providerId": "mock",
        "modelId": "model",
        "entries": [{ "kind": "user", "id": "e1", "at": 1763400000000i64, "text": "hello" }],
        "conversation": [],
    });
    if let Some(root) = root {
        body["workspaceRoot"] = json!(root.display().to_string());
    }
    write_session(dir, id, &body.to_string());
    id.to_owned()
}

#[test]
fn a_session_without_a_directory_carries_no_workspace() {
    let dir = temp_data_dir("scratch-fallback");
    let id = seed(&dir, "ses-AAAAAAAAA", None);
    let host = Host::new();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();

    let result = attach(&host, &dir, &mut state, "a1", &id);
    // No chosen directory: the answer invents no root and stamps no
    // record - scratch is never substituted for a workspace, and the
    // turn resolves to the sandbox default instead.
    assert!(
        result["runtime"]["workspaceRoot"]
            .as_str()
            .is_none_or(str::is_empty),
        "no root is invented: {result}"
    );
    assert!(
        result.get("workspace").is_none(),
        "no workspace rides the answer: {result}"
    );
    let records = openbutler_daemon::WorkspaceStore::new(&dir)
        .list_for_owner("")
        .expect("records");
    assert!(records.is_empty(), "nothing was stamped: {records:?}");
}

#[test]
fn scratch_directories_are_per_account_and_per_session() {
    let first = openbutler_daemon::config::session_scratch_root("usr-A", "ses-CCCCCCCCC");
    let second = openbutler_daemon::config::session_scratch_root("usr-A", "ses-DDDDDDDDD");
    let other = openbutler_daemon::config::session_scratch_root("usr-B", "ses-CCCCCCCCC");
    assert_ne!(first, second, "two sessions never share a directory");
    assert_ne!(first, other, "two accounts never share a directory");
    assert!(first.is_dir(), "created on demand: {first:?}");
    assert!(second.is_dir(), "created on demand: {second:?}");
    let _ = std::fs::remove_dir_all(&first);
    let _ = std::fs::remove_dir_all(&second);
    let _ = std::fs::remove_dir_all(&other);
}

#[test]
fn an_explicit_directory_still_wins() {
    let dir = temp_data_dir("scratch-explicit");
    let chosen = temp_data_dir("scratch-chosen");
    let id = seed(&dir, "ses-EEEEEEEEE", Some(&chosen));
    let host = Host::new();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();

    let result = attach(&host, &dir, &mut state, "a1", &id);
    assert_eq!(
        result["runtime"]["workspaceRoot"],
        json!(chosen.display().to_string())
    );
}

#[test]
fn the_removed_setting_still_loads_and_is_dropped_on_save() {
    let dir = temp_data_dir("scratch-legacy-setting");
    std::fs::write(
        openbutler_daemon::settings::settings_path(&dir),
        "defaultWorkspaceRoot: /work/legacy\n",
    )
    .expect("write the old settings file");

    let mut loaded =
        openbutler_daemon::settings::load_settings(&dir).expect("an old key still loads");
    openbutler_daemon::settings::save_settings(&dir, &mut loaded).expect("save");
    let text = std::fs::read_to_string(openbutler_daemon::settings::settings_path(&dir))
        .expect("read the saved file");
    assert!(
        !text.contains("defaultWorkspaceRoot"),
        "the next save drops the key: {text}"
    );
}
