//! A session that names no directory works in its own scratch: disposable,
//! dated, and never shared with another session. The default-workspace
//! setting is gone, and an old file that still carries it loads and is cleaned
//! on the next save.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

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
fn a_session_without_a_directory_works_in_its_own_scratch() {
    let dir = temp_data_dir("scratch-fallback");
    let id = seed(&dir, "ses-AAAAAAAAA", None);
    let host = Host::new();
    host.reload_settings(&dir).expect("settings load");
    let mut state = DispatchState::new();

    let result = attach(&host, &dir, &mut state, "a1", &id);
    let root = result["runtime"]["workspaceRoot"]
        .as_str()
        .expect("the runtime names a workspace");
    assert_eq!(
        PathBuf::from(root),
        openbutler_daemon::config::session_scratch_root(&id),
        "the fallback is the session's own scratch directory: {result}"
    );
    assert!(
        Path::new(root).is_dir(),
        "the scratch directory exists on disk: {root}"
    );
}

#[test]
fn two_sessions_never_share_a_scratch_directory() {
    let dir = temp_data_dir("scratch-isolation");
    let first = seed(&dir, "ses-CCCCCCCCC", None);
    let second = seed(&dir, "ses-DDDDDDDDD", None);
    let host = Host::new();
    host.reload_settings(&dir).expect("settings load");
    let mut first_state = DispatchState::new();
    let mut second_state = DispatchState::new();

    let a = attach(&host, &dir, &mut first_state, "a1", &first);
    let b = attach(&host, &dir, &mut second_state, "a2", &second);
    let a_root = a["runtime"]["workspaceRoot"].as_str().unwrap();
    let b_root = b["runtime"]["workspaceRoot"].as_str().unwrap();
    assert_ne!(a_root, b_root, "each session gets its own directory");
    assert!(Path::new(a_root).is_dir());
    assert!(Path::new(b_root).is_dir());
}

#[test]
fn an_explicit_directory_still_wins() {
    let dir = temp_data_dir("scratch-explicit");
    let chosen = temp_data_dir("scratch-chosen");
    let id = seed(&dir, "ses-EEEEEEEEE", Some(&chosen));
    let host = Host::new();
    host.reload_settings(&dir).expect("settings load");
    let mut state = DispatchState::new();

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
