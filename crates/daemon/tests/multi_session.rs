//! Two chats open at once, at the dispatch surface: each connection carries its
//! own chat, its own runtime view and its own frames.
//!
//! What is asked here is the multi-session contract: a turn prepared for one
//! chat must not repaint another chat's model, and a published frame must reach
//! only the connections subscribed to that chat.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{temp_data_dir, write_session};
use openbutler_daemon::dispatch::{DispatchState, Host, fanout::EventSink};
use openbutler_protocol::runtime::RuntimeViewData;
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

impl RecordingSink {
    fn frames(&self) -> Vec<String> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .map(|frame| String::from_utf8_lossy(frame).into_owned())
            .collect()
    }
}

fn attach_request(id: &str, chat: &str) -> DaemonRequest {
    DaemonRequest::new(id, "attach")
        .with("clientKind", json!("terminal"))
        .with("chatSessionId", json!(chat))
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

/// Attaches one connection to one chat, flushing the snapshot event to its own
/// sink exactly as the connection loop does.
fn attach(
    host: &Host,
    data_dir: &Path,
    state: &mut DispatchState,
    sink: &Arc<RecordingSink>,
    request_id: &str,
    chat: &str,
) -> Value {
    let response = call(host, data_dir, state, attach_request(request_id, chat));
    for frame in state.take_pending_events() {
        assert!(sink.try_send(frame), "the sink takes the snapshot");
    }
    success_result(response)
}

fn seed_chat(dir: &Path, id: &str, title: &str, model: &str) -> String {
    let body = json!({
        "version": 1,
        "id": id,
        "title": title,
        "createdAt": "2026-11-28T08:00:00.000Z",
        "updatedAt": "2026-11-28T08:00:00.000Z",
        "providerId": "mock",
        "modelId": model,
        "entries": [{ "kind": "user", "id": "e1", "at": 1763400000000i64, "text": "hello" }],
        "conversation": [],
    });
    write_session(dir, id, &body.to_string());
    id.to_owned()
}

/// The runtime view a prepared turn would publish, with the model it chose.
fn view(model: &str) -> RuntimeViewData {
    serde_json::from_value(json!({
        "supportsSessionAttachments": true,
        "supportsProjects": false,
        "workspaceRoot": "/work/demo",
        "modelName": model,
        "providerId": "mock",
        "modelId": model,
        "contextWindowTokens": null,
        "supportsVision": false,
        "reasoningVariants": [],
        "reasoningMetadataSource": null,
        "reasoningSupport": "model-unsupported",
        "reasoningDefault": "",
        "reasoningPreference": "",
        "showReasoningDefault": false,
    }))
    .expect("runtime fixture")
}

#[test]
fn a_chat_snapshot_carries_its_own_runtime_view() {
    let dir = temp_data_dir("multi-view");
    let first = seed_chat(&dir, "ses-AAAAAAAAA", "First", "model-a");
    let second = seed_chat(&dir, "ses-BBBBBBBBB", "Second", "model-b");
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");

    // A turn prepared for the first chat published its choice...
    host.set_runtime_view(&first, view("model-a"));

    // ...and the second chat still reads its own record's model.
    let sink = Arc::new(RecordingSink::default());
    let mut state = common::signed_in_state();
    state.set_sink(sink.clone());
    let result = attach(&host, &dir, &mut state, &sink, "a1", &second);
    assert_eq!(
        result["runtime"]["modelId"],
        json!("model-b"),
        "the second chat keeps its own model: {result}"
    );
    // The first chat keeps its own as well.
    let first_sink2 = Arc::new(RecordingSink::default());
    let mut first_state = common::signed_in_state();
    first_state.set_sink(first_sink2.clone());
    let first_result = attach(&host, &dir, &mut first_state, &first_sink2, "a2", &first);
    assert_eq!(
        first_result["runtime"]["modelId"],
        json!("model-a"),
        "the first chat keeps its own model: {first_result}"
    );
}

#[test]
fn each_connection_receives_only_its_own_chat() {
    let dir = temp_data_dir("multi-frames");
    let first = seed_chat(&dir, "ses-CCCCCCCCC", "First", "model-c");
    let second = seed_chat(&dir, "ses-DDDDDDDDD", "Second", "model-d");
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");

    let first_sink = Arc::new(RecordingSink::default());
    let second_sink = Arc::new(RecordingSink::default());
    let mut first_state = common::signed_in_state();
    first_state.set_sink(first_sink.clone());
    let mut second_state = common::signed_in_state();
    second_state.set_sink(second_sink.clone());

    let first_result = attach(&host, &dir, &mut first_state, &first_sink, "a1", &first);
    let second_result = attach(&host, &dir, &mut second_state, &second_sink, "a2", &second);

    assert_eq!(first_result["snapshot"]["session"]["id"], json!(first));
    assert_eq!(second_result["snapshot"]["session"]["id"], json!(second));

    // One snapshot frame each, and neither carries the other chat.
    let first_frames = first_sink.frames();
    let second_frames = second_sink.frames();
    assert_eq!(first_frames.len(), 1, "one frame for the first attach");
    assert_eq!(second_frames.len(), 1, "one frame for the second attach");
    assert!(first_frames[0].contains(&first), "{}", first_frames[0]);
    assert!(
        !first_frames[0].contains(&second),
        "the first connection must not see the second chat: {}",
        first_frames[0]
    );
    assert!(second_frames[0].contains(&second), "{}", second_frames[0]);
    assert!(
        !second_frames[0].contains(&first),
        "the second connection must not see the first chat: {}",
        second_frames[0]
    );
}

#[test]
fn attaching_a_chat_does_not_move_the_other_connection() {
    let dir = temp_data_dir("multi-rebind");
    let first = seed_chat(&dir, "ses-EEEEEEEEE", "First", "model-e");
    let second = seed_chat(&dir, "ses-FFFFFFFFF", "Second", "model-f");
    let host = Arc::new(Host::new());
    host.reload_settings(&dir).expect("settings load");

    let first_sink = Arc::new(RecordingSink::default());
    let second_sink = Arc::new(RecordingSink::default());
    let mut first_state = common::signed_in_state();
    first_state.set_sink(first_sink.clone());
    let mut second_state = common::signed_in_state();
    second_state.set_sink(second_sink.clone());

    attach(&host, &dir, &mut first_state, &first_sink, "a1", &first);
    attach(&host, &dir, &mut second_state, &second_sink, "a2", &second);
    // The first connection attaches again; the second plan's binding is its own.
    attach(&host, &dir, &mut first_state, &first_sink, "a3", &first);

    assert_eq!(first_state.current_session(), Some(first.as_str()));
    assert_eq!(second_state.current_session(), Some(second.as_str()));
}
