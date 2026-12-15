//! `attach` at the dispatch surface: the chat path and the non-chat
//! variant ladder — validation with the source's wording, the windowed
//! answer, the subscription, and the snapshot event that follows the
//! response.
//!
//! Source: legacy `daemon-host.ts` `attach` handler (L3312-3476),
//! `attachChat` (L1432), `validateAttachWorkspaceRoot` (L4200), read
//! 2026-11-17 (chat path) and 2026-11-21 (variant ladder). Deliberately
//! not here: the variant *success* paths — private and persistent
//! sessions with their snapshots need the M2 session runtime; a request
//! that passes every gate lands on the documented interim refusal.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{pretty_session, session_id, temp_data_dir, write_session};
use openbutler_daemon::WorkspaceStore;
use openbutler_daemon::dispatch::{DispatchState, Host, fanout::EventSink};
use openbutler_protocol::envelope::DaemonEvent;
use openbutler_protocol::session::WorkspaceKind;
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

/// A sink that records every published frame.
#[derive(Default)]
struct RecordingSink {
    frames: Mutex<Vec<Vec<u8>>>,
}

impl EventSink for RecordingSink {
    fn try_send(&self, frame: Vec<u8>) -> bool {
        self.frames.lock().unwrap().push(frame);
        true
    }
}

fn request(id: &str, pairs: &[(&str, Value)]) -> DaemonRequest {
    let mut request = DaemonRequest::new(id, "attach");
    for (key, value) in pairs {
        request = request.with(*key, value.clone());
    }
    request
}

fn call(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    request: DaemonRequest,
) -> DaemonResponse {
    openbutler_daemon::dispatch::handle(host, data_dir, state, &request)
}

fn success_result(response: DaemonResponse) -> Value {
    match response {
        DaemonResponse::Success { result, .. } => result,
        other => panic!("expected success, got {other:?}"),
    }
}

fn failure_text(response: DaemonResponse) -> String {
    match response {
        DaemonResponse::Failure { error, .. } => error,
        other => panic!("expected failure, got {other:?}"),
    }
}

/// Seeds one readable chat record and returns its id.
fn seed_chat(data_dir: &Path) -> String {
    let id = "ses-333333333".to_owned();
    let body = json!({
        "version": 1,
        "id": id,
        "title": "Attached chat",
        "createdAt": "2026-11-17T21:00:00.000Z",
        "updatedAt": "2026-11-17T21:00:00.000Z",
        "providerId": "mock",
        "modelId": "test-model",
        "entries": [
            {
                "kind": "user",
                "id": "e1",
                "at": 1763400000000i64,
                "text": "one",
            },
            {
                "kind": "user",
                "id": "e2",
                "at": 1763400001000i64,
                "text": "two",
            },
        ],
        "conversation": [],
    });
    write_session(data_dir, &id, &body.to_string());
    id
}

/// The acknowledgement travels as the FRAME id: the envelope consumes
/// `id`, so a payload copy can never arrive on the wire (found by live
/// testing - the payload parse always read "" and every ack failed
/// with "no such workspace"). Same target-in-frame-id pattern as
/// `job.cancel`.
#[test]
fn the_root_acknowledgement_travels_as_the_frame_id() {
    let dir = temp_data_dir("attach-ack");
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let sink = Arc::new(RecordingSink::default());
    state.set_sink(sink.clone());

    // The root must exist (canonicalize requires it) and must not
    // overlap the state set: a sibling temp directory, like the
    // folders a real client picks.
    let root_dir =
        std::env::temp_dir().join(format!("ob-test-attach-ack-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root_dir);
    std::fs::create_dir_all(&root_dir).expect("the workspace root");
    let root = root_dir.to_string_lossy().into_owned();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "a1",
            &[
                ("clientKind", json!("terminal")),
                ("workspaceRoot", json!(root)),
                ("isolatedSession", json!(true)),
            ],
        ),
    );
    for frame in state.take_pending_events() {
        assert!(sink.try_send(frame));
    }
    let result = success_result(response);
    let workspace_id = result["workspace"]["id"]
        .as_str()
        .expect("the workspace id")
        .to_owned();
    let binding = result["bindingKey"]
        .as_str()
        .expect("the binding key")
        .to_owned();

    // The ack: frame id = the workspace id, the binding echoed - the
    // wire's only possible form (the payload cannot carry `id`).
    let ack =
        DaemonRequest::new(&workspace_id, "workspace.acknowledge-root").with("bindingKey", binding);
    let acked = call(&host, &dir, &mut state, ack);
    success_result(acked);

    // The record carries the acknowledgement now.
    let record = openbutler_daemon::WorkspaceStore::new(&dir)
        .get(&workspace_id)
        .expect("the store answers")
        .expect("the record exists");
    assert!(
        record.root_warning_acknowledged_at.is_some(),
        "the frame id reached the store: {:?}",
        record.root_warning_acknowledged_at
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&root_dir);
}

#[test]
fn an_attach_answers_with_the_chat_snapshot_and_subscribes_the_sink() {
    let dir = temp_data_dir("attach-chat");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let sink = Arc::new(RecordingSink::default());
    state.set_sink(sink.clone());

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "a1",
            &[
                ("clientKind", json!("terminal")),
                ("chatSessionId", json!(session_id)),
            ],
        ),
    );
    // The connection's role: answer first, then flush the queued event.
    for frame in state.take_pending_events() {
        assert!(sink.try_send(frame));
    }
    let result = success_result(response);
    assert_eq!(result["sessionAttachments"], json!(true));
    assert_eq!(result["clientKind"], json!("terminal"));
    assert!(result["bindingKey"].as_str().is_some(), "a binding key");
    assert_eq!(result["snapshot"]["session"]["id"], json!(session_id));
    assert!(
        result["snapshot"]["session"]["entries"]
            .as_array()
            .map_or(0, |e| e.len())
            == 2,
        "the full transcript by default"
    );
    assert!(
        result["savedSessions"]
            .as_array()
            .is_some_and(|list| !list.is_empty()),
        "the picker list rides along"
    );

    // attachChat pushes the same tail window as an event, after the
    // response (daemon-host.ts L1459).
    let frames = sink.frames.lock().unwrap().clone();
    assert_eq!(frames.len(), 1, "one snapshot event after the answer");
    let event: DaemonEvent =
        serde_json::from_slice(frames[0].strip_suffix(b"\n").unwrap_or(&frames[0]))
            .expect("frame decodes");
    match event {
        DaemonEvent::Snapshot { snapshot, .. } => {
            assert_eq!(snapshot.session.meta.id, session_id);
        }
        other => panic!("expected a snapshot event, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_a_web_attach_may_window_the_transcript() {
    let dir = temp_data_dir("attach-window");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");

    // Web with a window: one entry, with the window markers.
    let mut state = common::signed_in_state();
    state.set_sink(Arc::new(RecordingSink::default()));
    let result = success_result(call(
        &host,
        &dir,
        &mut state,
        request(
            "w1",
            &[
                ("clientKind", json!("web")),
                ("chatSessionId", json!(session_id)),
                ("entriesWindow", json!(1)),
            ],
        ),
    ));
    assert_eq!(result["snapshot"]["entriesFrom"], json!(1));
    assert_eq!(result["snapshot"]["totalEntries"], json!(2));
    assert_eq!(
        result["snapshot"]["session"]["entries"]
            .as_array()
            .map_or(0, |e| e.len()),
        1,
        "the tail window only"
    );

    // Terminal ignores the field entirely (L3317): full transcript, no
    // window markers.
    let mut state = common::signed_in_state();
    state.set_sink(Arc::new(RecordingSink::default()));
    let result = success_result(call(
        &host,
        &dir,
        &mut state,
        request(
            "w2",
            &[
                ("clientKind", json!("terminal")),
                ("chatSessionId", json!(session_id)),
                ("entriesWindow", json!(1)),
            ],
        ),
    ));
    assert!(
        result["snapshot"]["entriesFrom"].is_null()
            || result["snapshot"].get("entriesFrom").is_none(),
        "a terminal attach never windows"
    );
    assert_eq!(
        result["snapshot"]["session"]["entries"]
            .as_array()
            .map_or(0, |e| e.len()),
        2
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attach_validation_keeps_the_source_wording() {
    let dir = temp_data_dir("attach-validate");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();

    // clientKind values (L3313).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "v1",
                &[
                    ("clientKind", json!("mobile")),
                    ("chatSessionId", json!(session_id)),
                ],
            ),
        )),
        "clientKind must be terminal or web."
    );

    // entriesWindow bounds, web only (L3319).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "v2",
                &[
                    ("clientKind", json!("web")),
                    ("chatSessionId", json!(session_id)),
                    ("entriesWindow", json!(0)),
                ],
            ),
        )),
        "entriesWindow must be an integer between 1 and 2000."
    );

    // An existing chat and a new one at once (L3334).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "v3",
                &[
                    ("clientKind", json!("terminal")),
                    ("chatSessionId", json!(session_id)),
                    ("newChatSession", json!(true)),
                ],
            ),
        )),
        "Choose an existing chat or a new chat."
    );

    // A chat attachment cannot double as another session kind (L3337).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "v4",
                &[
                    ("clientKind", json!("terminal")),
                    ("chatSessionId", json!(session_id)),
                    ("isolatedSession", json!(true)),
                ],
            ),
        )),
        "A chat attachment cannot also select a custodian, worker, or background session."
    );

    // Every attachment names what it attaches to (L3365).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request("v5", &[("clientKind", json!("terminal"))]),
        )),
        "Choose a chat or a session to attach."
    );

    // workspaceRoot must be absolute (L4203).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "v6",
                &[
                    ("clientKind", json!("terminal")),
                    ("chatSessionId", json!(session_id)),
                    ("workspaceRoot", json!("relative/path")),
                ],
            ),
        )),
        "workspaceRoot must be an absolute path on this host (got \"relative/path\"). Omit workspaceRoot to use this host's default workspace."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attach_boolean_fields_keep_their_own_wording() {
    let dir = temp_data_dir("attach-booleans");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();

    // isolatedSession may be any boolean (L3327): `false` selects
    // nothing, so the request falls to the nothing-selected sentence —
    // not to the boolean refusal.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "b1",
                &[
                    ("clientKind", json!("terminal")),
                    ("isolatedSession", json!(false)),
                ],
            ),
        )),
        "Choose a chat or a session to attach."
    );

    // newChatSession is exactly `true` or absent (L3346).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "b2",
                &[
                    ("clientKind", json!("terminal")),
                    ("newChatSession", json!(false)),
                ],
            ),
        )),
        "newChatSession must be true."
    );

    // The new-chat branch carries the chat path's exclusions (L3333):
    // a new chat cannot double as a custodian, worker, or background
    // session either.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "b3",
                &[
                    ("clientKind", json!("terminal")),
                    ("newChatSession", json!(true)),
                    ("isolatedSession", json!(true)),
                ],
            ),
        )),
        "A chat attachment cannot also select a custodian, worker, or background session."
    );

    // The workspaceRoot string gate runs before the path shape (L4202):
    // non-string and empty are the requireString sentence.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "b4",
                &[
                    ("clientKind", json!("terminal")),
                    ("chatSessionId", json!(session_id)),
                    ("workspaceRoot", json!(42)),
                ],
            ),
        )),
        "workspaceRoot must be a non-empty string under 32768 bytes."
    );
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "b5",
                &[
                    ("clientKind", json!("terminal")),
                    ("chatSessionId", json!(session_id)),
                    ("workspaceRoot", json!("")),
                ],
            ),
        )),
        "workspaceRoot must be a non-empty string under 32768 bytes."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------
// The binding gate. Source: daemon-host.ts — the pre-attach partition
// (L3179-3311), the attach handler (L3312), the bindingKey gate and
// attachment match (L3478-3486), the session.command resolution that
// runs only after the gate (L3492), the view-only gate (L3497), and
// session.load re-attaching through attachChat (L3621). Read
// 2026-11-19. Deliberately not here: the isolated/schedule/worker
// variant success paths — they need the M2 session runtime.

fn action_request(id: &str, action: &str, pairs: &[(&str, Value)]) -> DaemonRequest {
    let mut request = DaemonRequest::new(id, action);
    for (key, value) in pairs {
        request = request.with(*key, value.clone());
    }
    request
}

/// Attaches the seeded chat and returns the bindingKey the attach
/// answered with — what a real client stores and echoes back.
fn attach_and_key(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    session_id: &str,
) -> String {
    let response = call(
        host,
        data_dir,
        state,
        request(
            "attach-boot",
            &[
                ("clientKind", json!("terminal")),
                ("chatSessionId", json!(session_id)),
            ],
        ),
    );
    success_result(response)["bindingKey"]
        .as_str()
        .expect("the attach response carries a bindingKey")
        .to_owned()
}

#[test]
fn the_binding_gate_runs_before_any_handler_reads_the_request() {
    let dir = temp_data_dir("gate-order");
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();

    // No connection: even with a well-formed key the match refuses
    // before the handler would read anything — an empty command name
    // would say something else if resolution ran first.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request(
                "g1",
                "session.command",
                &[("name", json!("")), ("bindingKey", json!("/tmp"))],
            ),
        )),
        "This IPC client is not attached to that workspace."
    );
    // A valid name does not matter either: an unattached connection is
    // refused before the registry is consulted.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request("g2", "session.command", &[("name", json!("/compact"))]),
        )),
        "bindingKey must be a non-empty string under 32768 bytes."
    );
    // A key on an unattached connection answers the match refusal.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request("g3", "session.stop", &[("bindingKey", json!("/tmp"))]),
        )),
        "This IPC client is not attached to that workspace."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bound_connection_answers_only_with_its_own_binding_key() {
    let dir = temp_data_dir("gate-match");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let key = attach_and_key(&host, &dir, &mut state, &session_id);

    // A different key is another workspace: refused without reading.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request(
                "m1",
                "session.list",
                &[("bindingKey", json!("/somewhere/else"))]
            ),
        )),
        "This IPC client is not attached to that workspace."
    );
    // The key the attach answered with is accepted — and the string gate
    // still runs first, so an oversized key is a string error even here.
    let attached = call(
        &host,
        &dir,
        &mut state,
        action_request("m2", "session.list", &[("bindingKey", json!(key.clone()))]),
    );
    assert!(matches!(attached, DaemonResponse::Success { .. }));
    let oversized = "x".repeat(32769);
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request("m3", "session.list", &[("bindingKey", json!(oversized))]),
        )),
        "bindingKey must be a non-empty string under 32768 bytes."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The identity key case-folds on Windows only (scopeMapKey,
/// workspace-origin.ts L35): POSIX keeps the exact string.
#[cfg(windows)]
#[test]
fn the_binding_key_matches_case_insensitively_on_windows() {
    let dir = temp_data_dir("gate-case");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let key = attach_and_key(&host, &dir, &mut state, &session_id);

    let response = call(
        &host,
        &dir,
        &mut state,
        action_request(
            "c1",
            "session.list",
            &[("bindingKey", json!(key.to_uppercase()))],
        ),
    );
    assert!(
        matches!(response, DaemonResponse::Success { .. }),
        "a case-folded key must match on Windows, got {response:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn host_wide_actions_never_need_a_binding() {
    let dir = temp_data_dir("gate-pre-attach");
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();

    // The pre-attach partition answers with no bindingKey at all.
    let status = call(&host, &dir, &mut state, action_request("p1", "status", &[]));
    assert!(matches!(status, DaemonResponse::Success { .. }));
    // session.list is host-wide only while the connection is unattached
    // (L3303): the whole picker, no binding.
    let list = call(
        &host,
        &dir,
        &mut state,
        action_request("p2", "session.list", &[]),
    );
    assert!(matches!(list, DaemonResponse::Success { .. }));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_only_connection_may_read_but_not_send() {
    let dir = temp_data_dir("gate-readonly");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let key = attach_and_key(&host, &dir, &mut state, &session_id);
    state.read_only = true;

    // Not a view-only action: refused by the gate, before the handler
    // would even parse the message.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request("ro1", "session.send", &[("bindingKey", json!(key.clone()))]),
        )),
        "This subagent session is view-only."
    );
    // The view-only allow-list keeps reading and closing (L139).
    let listed = call(
        &host,
        &dir,
        &mut state,
        action_request("ro2", "session.list", &[("bindingKey", json!(key))]),
    );
    assert!(matches!(listed, DaemonResponse::Success { .. }));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_read_only_connection_cannot_reach_mutating_pre_attach_actions() {
    let dir = temp_data_dir("gate-readonly-preattach");
    let session_id = seed_chat(&dir);
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let _key = attach_and_key(&host, &dir, &mut state, &session_id);
    state.read_only = true;

    // A mutating pre-attach action must still hit the view-only gate:
    // the flag answers for every action, partition or not (the legacy
    // gate at L3497 never asked about partitions either).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request("ro3", "settings.setup", &[]),
        )),
        "This subagent session is view-only."
    );
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            action_request("ro4", "keys.add", &[]),
        )),
        "This subagent session is view-only."
    );

    // Reports are view-only reads: reading stays possible.
    for action in ["status", "about.report"] {
        let answer = call(&host, &dir, &mut state, action_request("ro5", action, &[]));
        assert!(
            matches!(answer, DaemonResponse::Success { .. }),
            "{action} stays readable: {answer:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_attached_session_list_scopes_to_the_bound_workspace() {
    let dir = temp_data_dir("gate-list-scope");
    let chat_a = common::session_id(1);
    let chat_b = common::session_id(2);
    common::write_session(
        &dir,
        &chat_a,
        &common::pretty_session(&chat_a, Some(r"C:\ws\alpha"), "Alpha", true),
    );
    common::write_session(
        &dir,
        &chat_b,
        &common::pretty_session(&chat_b, Some(r"C:\ws\beta"), "Beta", true),
    );
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");

    // Unattached: the whole picker.
    let mut browsing = common::signed_in_state();
    let all = success_result(call(
        &host,
        &dir,
        &mut browsing,
        action_request("s0", "session.list", &[]),
    ));
    let ids: Vec<&str> = all
        .get("sessions")
        .and_then(|answer| answer.as_array())
        .expect("session.list answers a row set")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    assert!(ids.contains(&chat_a.as_str()) && ids.contains(&chat_b.as_str()));

    // Attached: only the bound workspace's sessions (L3584 lists the
    // attachment's controller, one workspace).
    let mut attached = common::signed_in_state();
    let key = attach_and_key(&host, &dir, &mut attached, &chat_a);
    let scoped = success_result(call(
        &host,
        &dir,
        &mut attached,
        action_request("s1", "session.list", &[("bindingKey", json!(key))]),
    ));
    let ids: Vec<&str> = scoped
        .get("sessions")
        .and_then(|answer| answer.as_array())
        .expect("session.list answers a row set")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    assert!(
        ids.contains(&chat_a.as_str()),
        "the bound workspace's own chat must be listed, got {ids:?}"
    );
    assert!(
        !ids.contains(&chat_b.as_str()),
        "another workspace's chat must not leak into the scoped list, got {ids:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_load_rebinds_the_connection_to_the_loaded_chat() {
    let dir = temp_data_dir("gate-rebind");
    let chat_a = common::session_id(3);
    let chat_b = common::session_id(4);
    common::write_session(
        &dir,
        &chat_a,
        &common::pretty_session(&chat_a, Some(r"C:\ws\first"), "First", true),
    );
    common::write_session(
        &dir,
        &chat_b,
        &common::pretty_session(&chat_b, Some(r"C:\ws\second"), "Second", true),
    );
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let key_a = attach_and_key(&host, &dir, &mut state, &chat_a);

    // The load itself rides the current binding (L3621 is post-attach).
    let loaded = call(
        &host,
        &dir,
        &mut state,
        action_request(
            "l1",
            "session.load",
            &[("bindingKey", json!(key_a)), ("sessionId", json!(chat_b))],
        ),
    );
    assert!(matches!(loaded, DaemonResponse::Success { .. }));

    // The connection now belongs to the loaded chat's workspace: the old
    // key is another workspace's key, the loaded chat's root answers.
    assert_eq!(
        state.binding_key.as_deref(),
        Some(r"C:\ws\second"),
        "session.load rebinds through attachChat (L3633: bindingKey = chat.workspace.root)"
    );
    let stale = call(
        &host,
        &dir,
        &mut state,
        action_request(
            "l2",
            "session.list",
            &[("bindingKey", json!(r"C:\ws\first"))],
        ),
    );
    assert_eq!(
        failure_text(stale),
        "This IPC client is not attached to that workspace."
    );
    let fresh = call(
        &host,
        &dir,
        &mut state,
        action_request(
            "l3",
            "session.list",
            &[("bindingKey", json!(r"C:\ws\second"))],
        ),
    );
    assert!(matches!(fresh, DaemonResponse::Success { .. }));

    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------- the non-chat variant ladder
// Source: daemon-host.ts L3365-3440 (read 2026-11-21): every attachment
// names what it attaches to (L3365), then the custodian workspace (L3371),
// the worker-view gates (L3376-3384), the worker id ladders (L3388-3404)
// and the schedule lookup (L3420). A passing ladder opens its session:
// the isolated variant a fresh private record (L3414), the schedule
// variant its persistent record (L3436) under the runner's own ledger key.

/// A stored schedule under `schedules.json` (the store the lookup reads).
fn seed_schedule(dir: &Path, id: &str, workspace_root: &str) {
    openbutler_daemon::state::schedules::save(
        dir,
        &[openbutler_daemon::state::schedules::ScheduleState {
            id: id.to_owned(),
            name: "Variant-ladder schedule".to_owned(),
            enabled: true,
            workspace_root: workspace_root.to_owned(),
            origin_session_id: "ses-CSTDN0001".to_owned(),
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
}

#[test]
fn an_attach_that_selects_nothing_is_refused() {
    let dir = temp_data_dir("b2-empty");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(&host, &dir, &mut state, request("v1", &[]));
    assert_eq!(
        failure_text(response),
        "Choose a chat or a session to attach."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn isolated_false_is_not_a_selection() {
    // `isolatedSession !== true` — `false` passes the boolean gate and
    // still selects nothing (L3365).
    let dir = temp_data_dir("b2-false");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v2", &[("isolatedSession", json!(false))]),
    );
    assert_eq!(
        failure_text(response),
        "Choose a chat or a session to attach."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_custodian_data_directory_cannot_be_a_workspace() {
    let dir = temp_data_dir("b2-custodian");
    std::fs::create_dir_all(dir.join("custodian")).unwrap();
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v3",
            &[
                (
                    "workspaceRoot",
                    json!(dir.join("custodian").to_string_lossy()),
                ),
                ("isolatedSession", json!(true)),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "The OpenButler custodian data directory cannot be selected as a workspace."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_custodian_gate_runs_before_the_worker_gates() {
    // L3371 sits above L3376: with both gates tripped, the custodian
    // answer wins (order, not just wording).
    let dir = temp_data_dir("b2-order");
    std::fs::create_dir_all(dir.join("custodian")).unwrap();
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v4",
            &[
                (
                    "workspaceRoot",
                    json!(dir.join("custodian").to_string_lossy()),
                ),
                ("workerSessionId", json!(session_id(1))),
                ("runningWorkerOf", json!(session_id(2))),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "The OpenButler custodian data directory cannot be selected as a workspace."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_custodian_gate_sees_through_a_second_spelling_of_the_data_directory() {
    // The gate compared the canonical workspace root against the data
    // directory exactly as the caller spelled it. Any other spelling of the
    // same directory - an 8.3 short name on a runner, a junction, a `..`
    // leg - walked past it. The custodian root now goes through the same
    // normalizer as the workspace root.
    let dir = temp_data_dir("b2-custodian-spelling");
    std::fs::create_dir_all(dir.join("custodian")).unwrap();
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir.join("nested").join(".."),
        &mut state,
        request(
            "v5",
            &[
                (
                    "workspaceRoot",
                    json!(dir.join("custodian").to_string_lossy()),
                ),
                ("isolatedSession", json!(true)),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "The OpenButler custodian data directory cannot be selected as a workspace."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_worker_view_modes_are_refused() {
    let dir = temp_data_dir("b2-two-views");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v5",
            &[
                ("workerSessionId", json!(session_id(1))),
                ("runningWorkerOf", json!(session_id(2))),
            ],
        ),
    );
    assert_eq!(failure_text(response), "Choose one worker view mode.");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_worker_view_cannot_open_an_isolated_session() {
    let dir = temp_data_dir("b2-worker-iso");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v6",
            &[
                ("workerSessionId", json!(session_id(1))),
                ("isolatedSession", json!(true)),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "A worker view cannot also open an isolated or schedule session."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_worker_view_cannot_open_a_schedule() {
    let dir = temp_data_dir("b2-worker-sched");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v7",
            &[
                ("workerSessionId", json!(session_id(1))),
                ("scheduleId", json!("sched-1")),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "A worker view cannot also open an isolated or schedule session."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_schedule_cannot_open_with_an_isolated_session() {
    let dir = temp_data_dir("b2-sched-iso");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v8",
            &[
                ("scheduleId", json!("sched-1")),
                ("isolatedSession", json!(true)),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "A schedule session cannot also be an isolated one-shot session."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_worker_session_id_is_limited_to_128_characters() {
    let dir = temp_data_dir("b2-worker-len");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v9", &[("workerSessionId", json!("w".repeat(129)))]),
    );
    assert_eq!(
        failure_text(response),
        "workerSessionId must be a non-empty string under 128 bytes."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_worker_id_without_a_worker_record_is_refused() {
    // No worker ledger exists in this build, so `readWorkerRecord` is
    // always null here (L3401) — the source's own sentence, not an interim.
    let dir = temp_data_dir("b2-worker-record");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v10", &[("workerSessionId", json!(session_id(1)))]),
    );
    assert_eq!(
        failure_text(response),
        "That session is not a subagent worker."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_running_worker_of_is_limited_to_128_characters() {
    let dir = temp_data_dir("b2-running-len");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v11", &[("runningWorkerOf", json!("p".repeat(129)))]),
    );
    assert_eq!(
        failure_text(response),
        "runningWorkerOf must be a non-empty string under 128 bytes."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_running_worker_view_needs_a_running_worker() {
    // `runningWorkerId` scans the workers map (worker-service.ts L286);
    // no worker of this parent is busy, so the source answer stands.
    let dir = temp_data_dir("b2-running-none");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v12", &[("runningWorkerOf", json!(session_id(1)))]),
    );
    assert_eq!(
        failure_text(response),
        "That subagent is not running right now."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_isolated_attachment_opens_a_fresh_private_session() {
    // Passes selection, custodian and every conflict; the private
    // session (L3414) opens as a fresh record and the shared tail binds
    // the connection to it.
    let dir = temp_data_dir("b2-isolated");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v13", &[("isolatedSession", json!(true))]),
    );
    let first = success_result(response);
    let first_id = first["snapshot"]["session"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    assert_eq!(first["sessionAttachments"], json!(true));
    assert_eq!(
        first["snapshot"]["session"]["entries"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "a fresh isolated session starts empty"
    );
    // Each isolated attach opens ANOTHER session — `createPrivateSession`
    // never reuses one.
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v13b", &[("isolatedSession", json!(true))]),
    );
    let second = success_result(response);
    let second_id = second["snapshot"]["session"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    assert_ne!(first_id, second_id, "every isolated attach is fresh");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_schedule_id_is_limited_to_64_characters() {
    let dir = temp_data_dir("b2-sched-len");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v14", &[("scheduleId", json!("s".repeat(65)))]),
    );
    assert_eq!(
        failure_text(response),
        "scheduleId must be a non-empty string under 64 bytes."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_schedule_does_not_belong() {
    let dir = temp_data_dir("b2-sched-unknown");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("v15", &[("scheduleId", json!("sched-none"))]),
    );
    assert_eq!(
        failure_text(response),
        "The schedule does not belong to the requested workspace."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_schedule_from_another_workspace_does_not_belong() {
    let dir = temp_data_dir("b2-sched-mismatch");
    let other = temp_data_dir("sched-other");
    let requested = temp_data_dir("sched-requested");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(&requested).unwrap();
    seed_schedule(&dir, "sched-1", &other.to_string_lossy());
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v16",
            &[
                ("scheduleId", json!("sched-1")),
                ("workspaceRoot", json!(requested.to_string_lossy())),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "The schedule does not belong to the requested workspace."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_schedule_attachment_opens_the_persistent_session() {
    // The lookup and the workspace compare both pass (L3433-3435), and
    // `getPersistentSession` (L3436) answers with the schedule's own
    // session — bound to the workspace, stable across attaches.
    let dir = temp_data_dir("b2-sched-match");
    let requested = temp_data_dir("sched-here");
    std::fs::create_dir_all(&requested).unwrap();
    seed_schedule(&dir, "sched-1", &requested.to_string_lossy());
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v17",
            &[
                ("scheduleId", json!("sched-1")),
                ("workspaceRoot", json!(requested.to_string_lossy())),
            ],
        ),
    );
    let first = success_result(response);
    let first_id = first["snapshot"]["session"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let binding = first["bindingKey"]
        .as_str()
        .expect("binding key")
        .to_owned();
    assert_eq!(first["sessionAttachments"], json!(true));

    // A second attach resolves the SAME record — the ledger state key the
    // runner mints (`session:schedule:<id>`, pump.rs) is the one source.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "v17b",
            &[
                ("scheduleId", json!("sched-1")),
                ("workspaceRoot", json!(requested.to_string_lossy())),
            ],
        ),
    );
    let second = success_result(response);
    assert_eq!(
        second["snapshot"]["session"]["id"].as_str(),
        Some(first_id.as_str()),
        "the schedule's session persists across attaches"
    );
    // The binding is real: a gated action with the echoed key reaches its
    // handler and loads the very record the attach opened.
    let load = call(
        &host,
        &dir,
        &mut state,
        action_request(
            "v17c",
            "session.load",
            &[
                ("sessionId", json!(first_id)),
                ("bindingKey", json!(binding)),
            ],
        ),
    );
    let load_value = serde_json::to_value(&load).expect("serializable");
    assert_eq!(load_value["ok"], json!(true), "{load_value}");
    let _ = std::fs::remove_dir_all(&dir);
}

// --- the workspace record on the answer --------------------------------------

#[test]
fn attach_without_a_selection_carries_no_workspace() {
    let dir = temp_data_dir("attach-scratch");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("w1", &[("newChatSession", json!(true))]),
    );
    let result = success_result(response);
    // No chosen directory: no workspace on the answer, none on the
    // session - the turn resolves to the sandbox default instead of
    // a scratch record (the owner's model: scratch is never a
    // workspace).
    assert!(
        result.get("workspace").is_none(),
        "no workspace rides the answer: {result}"
    );
    assert!(
        result["snapshot"]["session"].get("workspaceRoot").is_none(),
        "the draft named no directory: {result}"
    );
    let records = WorkspaceStore::new(&dir)
        .list_for_owner("")
        .expect("records");
    assert!(records.is_empty(), "nothing was stamped: {records:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attach_with_a_root_creates_a_selected_record_owned_by_the_account() {
    let dir = temp_data_dir("attach-root");
    let workspace = temp_data_dir("attach-root-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "w2",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(workspace.display().to_string())),
            ],
        ),
    );
    let result = success_result(response);
    assert_eq!(result["workspace"]["kind"], json!("selected"));
    let id = result["workspace"]["id"].as_str().expect("id");
    let record = WorkspaceStore::new(&dir)
        .get(id)
        .expect("get")
        .expect("the record exists");
    assert_eq!(
        record.owner, "usr-TEST000001",
        "attach carries the account; the record is owned by it"
    );
    assert_eq!(record.kind, WorkspaceKind::Selected);
    assert_eq!(record.root, result["workspace"]["root"].as_str().unwrap());
    assert!(
        std::path::Path::new(&record.root).is_dir(),
        "the record points at the real directory"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_attach_answer_carries_the_workspace_view() {
    let dir = temp_data_dir("attach-view");
    let chosen = temp_data_dir("attach-view-workspace");
    std::fs::create_dir_all(&chosen).unwrap();
    let sid = session_id(1);
    write_session(
        &dir,
        &sid,
        &pretty_session(&sid, Some(&chosen.display().to_string()), "view chat", true),
    );
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("w3", &[("chatSessionId", json!(sid))]),
    );
    let result = success_result(response);
    let view = &result["workspace"];
    let id = view["id"].as_str().expect("id");
    assert!(id.starts_with("wsk-"), "a registry id: {id}");
    assert_eq!(view["host"], json!("client"));
    assert!(view["root"].as_str().is_some(), "the root travels");
    // The disk agrees with the answer.
    let record = WorkspaceStore::new(&dir)
        .get(id)
        .expect("get")
        .expect("the record exists");
    assert_eq!(record.root, view["root"].as_str().unwrap());
    // And the snapshot meta carries the same binding (meta flattens
    // into the session object on the wire).
    assert_eq!(
        result["snapshot"]["session"]["workspaceId"],
        json!(id),
        "the snapshot and the answer name the same record"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_new_chat_attach_creates_a_fresh_draft_and_binds_the_connection() {
    let dir = temp_data_dir("attach-new-chat");
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::signed_in_state();
    let sink = Arc::new(RecordingSink::default());
    state.set_sink(sink.clone());

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "n1",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
            ],
        ),
    );
    let result = success_result(response);
    let draft_id = result["snapshot"]["session"]["id"]
        .as_str()
        .expect("draft id")
        .to_owned();
    assert!(!draft_id.is_empty());
    assert_eq!(
        result["snapshot"]["session"]["entries"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "a fresh chat starts empty"
    );
    assert_eq!(result["sessionAttachments"], json!(true));
    let binding_key = result["bindingKey"]
        .as_str()
        .expect("binding key")
        .to_owned();
    // (The empty draft is deliberately absent from `savedSessions`: the
    // picker excludes drafts without a user message — persistence is
    // proven by the load below, which reads the record from disk.)
    // The queued snapshot event flushed, same as the chat path.
    for frame in state.take_pending_events() {
        assert!(sink.try_send(frame));
    }
    // The binding is real: a gated action with the echoed key reaches its
    // handler and loads the very chat the attach created.
    let load = call(
        &host,
        &dir,
        &mut state,
        action_request(
            "n2",
            "session.load",
            &[
                ("sessionId", json!(draft_id)),
                ("bindingKey", json!(binding_key)),
            ],
        ),
    );
    let load_value = serde_json::to_value(&load).expect("serializable");
    assert_eq!(load_value["ok"], json!(true), "{load_value}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_existing_chat_without_a_root_carries_no_workspace_and_binds_to_itself() {
    let dir = temp_data_dir("attach-existing-scratch");
    let sid = session_id(50);
    write_session(
        &dir,
        &sid,
        &pretty_session(&sid, None, "rootless chat", true),
    );
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request("w50", &[("chatSessionId", json!(sid))]),
    );
    let result = success_result(response);
    // Scratch is never stamped as a workspace: the answer carries no
    // view, and the rootless connection binds to its own session so
    // the gated actions still have an echo to match.
    assert!(
        result.get("workspace").is_none(),
        "no workspace rides the answer: {result}"
    );
    assert_eq!(
        result["bindingKey"].as_str(),
        Some(sid.as_str()),
        "a rootless attach binds to the session"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn choosing_the_data_directory_as_a_root_is_refused() {
    let dir = temp_data_dir("attach-state-root");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "w-st",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(dir.display().to_string())),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        openbutler_daemon::self_protected::REFUSAL,
        "the data directory itself is refused as a root"
    );

    let under = dir.join("nested");
    std::fs::create_dir_all(&under).unwrap();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "w-st2",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(under.display().to_string())),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        openbutler_daemon::self_protected::REFUSAL,
        "a path under the data directory is refused too"
    );

    let normal = temp_data_dir("attach-normal-root");
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "w-st3",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(normal.display().to_string())),
            ],
        ),
    );
    let result = success_result(response);
    assert!(
        result["snapshot"]["session"]["id"].as_str().is_some(),
        "a normal directory still opens"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&normal);
}

#[test]
fn a_root_that_contains_the_data_dir_is_refused() {
    // The B-02 shape: a root that covers the state set would grant the
    // keys along with the workspace.
    let dir = temp_data_dir("attach-contains-root");
    let parent = dir
        .parent()
        .expect("temp parent")
        .to_string_lossy()
        .into_owned();
    let host = Host::new();
    let mut state = common::signed_in_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "w-ct",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(parent)),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        openbutler_daemon::self_protected::REFUSAL,
        "a root covering the state set is refused"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --- the origin machine on the selection --------------------------------------

#[test]
fn a_selection_stamps_the_declared_origin_or_the_daemons_own() {
    let dir = temp_data_dir("attach-origin");
    let workspace = temp_data_dir("attach-origin-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let other = temp_data_dir("attach-origin-workspace-other");
    std::fs::create_dir_all(&other).unwrap();
    let host = Host::new();
    let mut state = common::signed_in_state();

    // With originId: the client's own machine lands on the record.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "o1",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(workspace.display().to_string())),
                ("originId", json!("/home/u/machine-b")),
            ],
        ),
    );
    let result = success_result(response);
    let id = result["workspace"]["id"].as_str().expect("id");
    let record = WorkspaceStore::new(&dir)
        .get(id)
        .expect("get")
        .expect("the record exists");
    assert_eq!(
        record.origin, "/home/u/machine-b",
        "the declared origin rides the record"
    );

    // Without originId: the daemon stamps its own machine id - the
    // client never becomes the source of truth by omission.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "o2",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(other.display().to_string())),
            ],
        ),
    );
    let result = success_result(response);
    let id = result["workspace"]["id"].as_str().expect("id");
    let record = WorkspaceStore::new(&dir)
        .get(id)
        .expect("get")
        .expect("the record exists");
    assert_eq!(
        record.origin,
        openbutler_daemon::config::machine_id(&dir),
        "an absent originId falls back to this install's machine id"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn origin_id_gates_the_same_way_every_payload_string_does() {
    let dir = temp_data_dir("attach-origin-gate");
    let workspace = temp_data_dir("attach-origin-gate-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let host = Host::new();
    let mut state = common::signed_in_state();

    // Non-string origin: the payload string gate, with its own name.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "g1",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(workspace.display().to_string())),
                ("originId", json!(42)),
            ],
        ),
    );
    assert!(
        failure_text(response).contains("originId"),
        "the gate names the field it refused"
    );

    // Over the64-byte cap: refused before anything is stamped.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "g2",
            &[
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(workspace.display().to_string())),
                ("originId", json!("m".repeat(65))),
            ],
        ),
    );
    assert!(
        failure_text(response).contains("originId"),
        "a too-long origin is refused by name"
    );
    let records = WorkspaceStore::new(&dir)
        .list_for_owner("usr-TEST000001")
        .expect("records");
    assert!(records.is_empty(), "nothing was stamped: {records:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Local execution is a machine-local fact: a remote connection that
/// omits `originId` — or names this daemon — is refused instead of
/// silently stamping a daemon-local workspace record; naming its own
/// machine succeeds with `local_ok` false, and the machine-local
/// door keeps the omitted-origin default.
#[test]
fn a_remote_attach_cannot_stamp_a_daemon_local_workspace() {
    let dir = temp_data_dir("attach-locality");
    // The candidate root sits OUTSIDE the data dir (a root inside it
    // would meet the state-set refusal before locality is judged).
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir()
        .join(format!("ob-attach-locality-{}-{stamp}", std::process::id()))
        .join("ws-root");
    std::fs::create_dir_all(&root).unwrap();
    // Declare the canonical spelling in every attach: the daemon
    // canonicalizes machine-local selections itself, so a declared
    // path that differs only by \.?\ / short-name spelling would
    // stamp a second row instead of meeting the first (CI temp dirs
    // differ from local ones here).
    let root = std::fs::canonicalize(&root).unwrap();
    #[cfg(windows)]
    let root = {
        let text = root.to_string_lossy().into_owned();
        std::path::PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned())
    };
    let host = Host::new();
    let owner = "usr-TEST000001";
    let record_for = |dir: &Path| {
        WorkspaceStore::new(dir)
            .list_for_owner(owner)
            .expect("records")
            .into_iter()
            .find(|r| r.root.ends_with("ws-root"))
    };

    // Remote + omitted origin: refused, nothing stamped.
    let mut remote = common::signed_in_state();
    remote.set_remote(true);
    let text = failure_text(call(
        &host,
        &dir,
        &mut remote,
        request(
            "l1",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(root.display().to_string())),
            ],
        ),
    ));
    assert!(text.contains("origin"), "refusal names the origin: {text}");
    assert!(record_for(&dir).is_none(), "nothing was stamped");

    // Remote + this daemon named explicitly: same refusal.
    let daemon_origin = openbutler_daemon::config::machine_id(&dir);
    let text = failure_text(call(
        &host,
        &dir,
        &mut remote,
        request(
            "l2",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(root.display().to_string())),
                ("originId", json!(daemon_origin)),
            ],
        ),
    ));
    assert!(text.contains("origin"), "refusal names the origin: {text}");
    assert!(record_for(&dir).is_none(), "nothing was stamped");

    // Remote + its own machine named: succeeds, not local.
    let mut remote2 = common::signed_in_state();
    remote2.set_remote(true);
    let _ = success_result(call(
        &host,
        &dir,
        &mut remote2,
        request(
            "l3",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(root.display().to_string())),
                ("originId", json!("machine-other-1")),
            ],
        ),
    ));
    let record = record_for(&dir).expect("stamped");
    assert_eq!(record.origin, "machine-other-1");
    assert!(!record.local_ok, "a remote-selected origin is never local");

    // Machine-local door + omitted origin: the historical default,
    // stamped local.
    let mut local = common::signed_in_state();
    let _ = success_result(call(
        &host,
        &dir,
        &mut local,
        request(
            "l4",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(root.display().to_string())),
            ],
        ),
    ));
    // First writer wins per (owner, root): the record above already
    // exists with the foreign origin, so this attach binds to it
    // unchanged — locality is stamped once, never rewritten.
    let record = record_for(&dir).expect("record");
    assert_eq!(record.origin, "machine-other-1", "first stamp stands");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

/// The pipe door widens nothing for a named account: a member
/// signed in locally (never marked remote) still cannot stamp a
/// daemon-local Client workspace — that claim belongs to an
/// unrestricted caller (machine identity or `sessions.any`).
#[test]
fn a_pipe_member_attach_cannot_stamp_a_daemon_local_workspace() {
    let dir = temp_data_dir("attach-locality-pipe");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir()
        .join(format!("ob-attach-pipe-{}-{stamp}", std::process::id()))
        .join("ws-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    #[cfg(windows)]
    let root = {
        let text = root.to_string_lossy().into_owned();
        std::path::PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned())
    };
    let host = Host::new();

    let mut pipe_member = common::signed_in_state();
    pipe_member.set_user("usr-MEMBER0001");
    pipe_member.set_role("member");
    pipe_member.set_capabilities([
        "catalog.read".to_owned(),
        "notifications".to_owned(),
        "self".to_owned(),
        "sessions.read".to_owned(),
        "sessions.write".to_owned(),
        "status.read".to_owned(),
    ]);
    let text = failure_text(call(
        &host,
        &dir,
        &mut pipe_member,
        request(
            "p1",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(root.display().to_string())),
            ],
        ),
    ));
    assert!(text.contains("origin"), "refusal names the origin: {text}");
    let records = WorkspaceStore::new(&dir)
        .list_for_owner("usr-MEMBER0001")
        .expect("records");
    assert!(records.is_empty(), "nothing was stamped: {records:?}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

/// A client-hosted selection is declared, not canonicalized on this
/// host: a root that exists only on the client's machine attaches
/// fine (the executor validates it at job time), while a daemon
/// root must still exist here. A root inside the caller's own
/// account sandbox tree stamps a Container record.
#[test]
fn a_client_root_is_declared_and_a_sandbox_root_is_container() {
    use openbutler_protocol::session::ExecutionHost;

    let dir = temp_data_dir("attach-grant");
    let host = Host::new();

    // Remote + foreign origin + a path this filesystem has never seen:
    // declared verbatim, never canonicalized here.
    let mut remote = common::signed_in_state();
    remote.set_remote(true);
    let declared = r"C:\ob-client-only-xyz\project";
    let result = success_result(call(
        &host,
        &dir,
        &mut remote,
        request(
            "g1",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(declared)),
                ("originId", json!("machine-client-9")),
            ],
        ),
    ));
    assert_eq!(
        result["workspace"]["root"].as_str(),
        Some(declared),
        "the declared client root is stored as-is: {result:?}"
    );
    let record = WorkspaceStore::new(&dir)
        .list_for_owner("usr-TEST000001")
        .expect("records")
        .into_iter()
        .find(|r| r.root == declared)
        .expect("client record");
    assert_eq!(record.origin, "machine-client-9");
    assert!(!record.local_ok, "a client root never routes local");
    assert_eq!(record.host, ExecutionHost::Client);

    // Machine-local + a root inside the caller's own sandbox tree:
    // stamps a Container record (the agent's per-account computer).
    let owner = "usr-TEST000001";
    let tree_root = openbutler_daemon::sandbox::lifecycle::account_tree(&dir)
        .join(owner)
        .join("root")
        .join("proj");
    std::fs::create_dir_all(&tree_root).unwrap();
    let mut local = common::signed_in_state();
    let _ = success_result(call(
        &host,
        &dir,
        &mut local,
        request(
            "g2",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(tree_root.display().to_string())),
            ],
        ),
    ));
    let record = WorkspaceStore::new(&dir)
        .list_for_owner(owner)
        .expect("records")
        .into_iter()
        .find(|r| r.root.ends_with("proj"))
        .expect("container record");
    assert_eq!(
        record.host,
        ExecutionHost::Container,
        "own sandbox tree is container"
    );
    assert!(!record.local_ok, "container records never route local");

    // The same tree under ANOTHER account is not this caller's
    // container: it stamps a plain client record instead.
    let foreign_root = openbutler_daemon::sandbox::lifecycle::account_tree(&dir)
        .join("usr-OTHER00001")
        .join("root")
        .join("proj");
    std::fs::create_dir_all(&foreign_root).unwrap();
    let mut local2 = common::signed_in_state();
    let _ = success_result(call(
        &host,
        &dir,
        &mut local2,
        request(
            "g3",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(foreign_root.display().to_string())),
            ],
        ),
    ));
    let record = WorkspaceStore::new(&dir)
        .list_for_owner(owner)
        .expect("records")
        .into_iter()
        .find(|r| r.root.ends_with("proj") && r.host == ExecutionHost::Client)
        .expect("foreign tree stamps client");
    assert!(record.local_ok, "a same-machine selection stays local");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A remote member's state, for the provenance pins below.
fn member_remote_state() -> DispatchState {
    let mut state = DispatchState::new();
    state.set_actor("ses-TEST0000001");
    state.set_user("usr-MEMBER001");
    state.set_role("member");
    state.set_capabilities(
        [
            "sessions.read",
            "sessions.write",
            "catalog.read",
            "status.read",
            "notifications",
            "self",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    state.set_remote(true);
    state
}

/// Regression (security hunt): re-attaching an existing chat without
/// an origin must never re-stamp locality. The legacy branch used to
/// default the origin to this daemon, flipping a foreign row to
/// `local_ok=true` — the exact bit routing trusts for daemon-local
/// execution.
#[test]
fn a_legacy_reattach_never_flips_a_foreign_rows_locality() {
    let dir = temp_data_dir("attach-locality-flip");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir()
        .join(format!("ob-attach-flip-{}-{stamp}", std::process::id()))
        .join("ws-root");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    #[cfg(windows)]
    let root = {
        let text = root.to_string_lossy().into_owned();
        std::path::PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned())
    };
    let host = Host::new();
    let record_for = |dir: &Path| {
        WorkspaceStore::new(dir)
            .list_for_owner("usr-MEMBER001")
            .expect("records")
            .into_iter()
            .find(|r| r.root.ends_with("ws-root"))
    };

    let mut member = member_remote_state();
    let result = success_result(call(
        &host,
        &dir,
        &mut member,
        request(
            "f1",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("workspaceRoot", json!(root.display().to_string())),
                ("originId", json!("machine-other-1")),
            ],
        ),
    ));
    let draft_id = result["snapshot"]["session"]["id"]
        .as_str()
        .expect("draft id")
        .to_owned();
    let record = record_for(&dir).expect("stamped");
    assert_eq!(record.origin, "machine-other-1");
    assert!(!record.local_ok, "a foreign selection is never local");

    // Re-attach the same chat omitting originId: provenance stands.
    let mut member2 = member_remote_state();
    let _ = success_result(call(
        &host,
        &dir,
        &mut member2,
        request(
            "f2",
            &[
                ("clientKind", json!("terminal")),
                ("chatSessionId", json!(draft_id)),
            ],
        ),
    ));
    let record = record_for(&dir).expect("still stamped");
    assert_eq!(
        record.origin, "machine-other-1",
        "origin is never rewritten"
    );
    assert!(
        !record.local_ok,
        "a legacy re-attach must not earn daemon locality"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

/// Regression (security hunt): the custodian session is the machine's
/// own conversation, not a chat a connection opens. `session.load`
/// refuses it; `attach` must refuse it the same way instead of
/// handing back the snapshot.
#[test]
fn the_custodian_cannot_be_opened_through_attach() {
    let dir = temp_data_dir("attach-custodian");
    let body = json!({
        "version": 1,
        "id": "ses-CSTDN0000",
        "title": "Custodian",
        "createdAt": "2026-11-17T21:00:00.000Z",
        "updatedAt": "2026-11-17T21:00:00.000Z",
        "providerId": "mock",
        "modelId": "test-model",
        "entries": [
            { "kind": "user", "id": "e1", "at": 1763400000000i64, "text": "internal" }
        ],
        "conversation": [],
    });
    write_session(&dir, "ses-CSTDN0000", &body.to_string());
    let host = Host::new();
    let mut state = common::signed_in_state();
    let text = failure_text(call(
        &host,
        &dir,
        &mut state,
        request(
            "a1",
            &[
                ("clientKind", json!("terminal")),
                ("chatSessionId", json!("ses-CSTDN0000")),
            ],
        ),
    ));
    assert!(
        text.contains("not a chat"),
        "attach answers the custodian refusal: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Policy axes carried on attach stamp the session (fresh at
/// creation, re-stamped on a continued attach) and the runtime
/// view reports the stamped triple on every later attach.
#[test]
fn attach_stamps_policy_axes_and_re_stamps_on_continue() {
    let dir = temp_data_dir("attach-policy-stamp");
    let host = Host::new();
    let mut state = common::signed_in_state();
    let fresh = success_result(call(
        &host,
        &dir,
        &mut state,
        request(
            "p1",
            &[
                ("clientKind", json!("terminal")),
                ("newChatSession", json!(true)),
                ("providerId", json!("mock")),
                ("modelId", json!("test-model")),
                ("sandboxMode", json!("read-only")),
                ("approvalPolicy", json!("never")),
                ("approvalsReviewer", json!("auto-review")),
            ],
        ),
    ));
    assert_eq!(
        fresh["runtime"]["sandboxMode"],
        json!("read-only"),
        "{fresh}"
    );
    assert_eq!(
        fresh["runtime"]["approvalPolicy"],
        json!("never"),
        "{fresh}"
    );
    assert_eq!(
        fresh["runtime"]["approvalsReviewer"],
        json!("auto-review"),
        "{fresh}"
    );
    let id = fresh["snapshot"]["session"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();

    // A continued attach carrying a new axis re-stamps it; axes it
    // does not carry keep their stamped values.
    let restamped = success_result(call(
        &host,
        &dir,
        &mut state,
        request(
            "p2",
            &[
                ("clientKind", json!("terminal")),
                ("chatSessionId", json!(id)),
                ("sandboxMode", json!("danger-full-access")),
            ],
        ),
    ));
    assert_eq!(
        restamped["runtime"]["sandboxMode"],
        json!("danger-full-access"),
        "{restamped}"
    );
    assert_eq!(
        restamped["runtime"]["approvalPolicy"],
        json!("never"),
        "{restamped}"
    );

    // A plain continued attach finds the stamp exactly as left.
    let again = success_result(call(
        &host,
        &dir,
        &mut state,
        request(
            "p3",
            &[
                ("clientKind", json!("terminal")),
                ("chatSessionId", json!(id)),
            ],
        ),
    ));
    assert_eq!(
        again["runtime"]["sandboxMode"],
        json!("danger-full-access"),
        "{again}"
    );
    assert_eq!(
        again["runtime"]["approvalsReviewer"],
        json!("auto-review"),
        "{again}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
