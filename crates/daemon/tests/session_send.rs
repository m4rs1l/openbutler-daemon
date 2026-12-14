//! `session.send` at the dispatch surface: the message contract, the
//! accept-immediately answer, and the turn handed to the executor seam.
//!
//! Source: legacy `daemon-host.ts` case `session.send` (L3501) and
//! `parseQueuedMessage` (L4104), read 2026-11-17. Images are decoded and
//! validated inside the parser, exactly like the source, and the executor
//! stores the accepted bytes as attachments.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::{session_id, temp_data_dir, with_binding, write_session};
use openbutler_daemon::agent::{ControlOutcome, TurnExecutor, TurnRequest};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::entry::UserEntrySource;
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

/// What dispatch handed over for `session.answer`.
type Answered = (String, String, Option<String>);

/// The seam's test double: records what dispatch handed over.
#[derive(Clone, Default)]
struct RecordingExecutor {
    sent: Arc<Mutex<Vec<(String, TurnRequest)>>>,
    approvals: Arc<Mutex<Vec<(String, String, bool)>>>,
    stops: Arc<Mutex<Vec<String>>>,
    answers: Arc<Mutex<Vec<Answered>>>,
    /// What each control call reports back; a test drives the
    /// refused outcomes through these.
    approve_outcome: Arc<Mutex<ControlOutcome>>,
    stop_outcome: Arc<Mutex<ControlOutcome>>,
    answer_outcome: Arc<Mutex<ControlOutcome>>,
}

impl TurnExecutor for RecordingExecutor {
    fn spawn_turn(self: Arc<Self>, session_id: String, request: TurnRequest) {
        self.sent.lock().unwrap().push((session_id, request));
    }

    fn approve(&self, session_id: &str, approval_id: &str, approved: bool) -> ControlOutcome {
        self.approvals.lock().unwrap().push((
            session_id.to_owned(),
            approval_id.to_owned(),
            approved,
        ));
        *self.approve_outcome.lock().unwrap()
    }

    fn stop(&self, session_id: &str, _keep_queue: bool) -> ControlOutcome {
        self.stops.lock().unwrap().push(session_id.to_owned());
        *self.stop_outcome.lock().unwrap()
    }

    fn manage_queue(
        &self,
        _session_id: &str,
        _message_id: &str,
        _action: openbutler_daemon::agent::QueueAction,
    ) -> Result<(), String> {
        Ok(())
    }

    fn is_busy(&self, _session_id: &str) -> bool {
        false
    }

    fn compact(self: Arc<Self>, _session_id: String, _recovery: bool) {}

    fn has_live_session(&self, _session_id: &str) -> bool {
        false
    }

    fn spawn_turn_for_event(
        self: Arc<Self>,
        _session_id: String,
        _request: TurnRequest,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(()));
        rx
    }

    fn answer(
        &self,
        session_id: &str,
        question_id: &str,
        answer: Option<String>,
    ) -> ControlOutcome {
        self.answers
            .lock()
            .unwrap()
            .push((session_id.to_owned(), question_id.to_owned(), answer));
        *self.answer_outcome.lock().unwrap()
    }
}

fn request(id: &str, action: &str, pairs: &[(&str, Value)]) -> DaemonRequest {
    let mut request = DaemonRequest::new(id, action);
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
    let request = with_binding(state, request);
    dispatch::handle(host, data_dir, state, &request)
}

fn success_result(response: DaemonResponse) -> Value {
    let DaemonResponse::Success { result, .. } = response else {
        panic!("expected a success envelope, got {response:?}");
    };
    result
}

fn failure_text(response: DaemonResponse) -> String {
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("expected a failure envelope, got {response:?}");
    };
    error
}

fn send_request(message: Value) -> DaemonRequest {
    request("r1", "session.send", &[("message", message)])
}

fn message(text: &str, images: Value) -> Value {
    json!({ "text": text, "images": images })
}

/// A chat with a resolvable provider: `mock` in settings.yaml (url) and
/// config.yaml (secret key), model and workspace on the record.
fn seed_chat(dir: &Path) -> String {
    std::fs::write(
        dir.join("settings.yaml"),
        "providers:\n  mock:\n    enabled: true\n    url: http://127.0.0.1:9/v1\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        "providers:\n  mock:\n    keys:\n      - sk-test-key\n",
    )
    .unwrap();
    let id = session_id(7);
    let body = format!(
        "{{\n  \"version\": 1,\n  \"id\": \"{id}\",\n  \"title\": \"send chat\",\n  \"createdAt\": \"2026-11-17T00:00:00.000Z\",\n  \"updatedAt\": \"2026-11-17T00:00:00.000Z\",\n  \"providerId\": \"mock\",\n  \"modelId\": \"test-model\",\n  \"workspaceRoot\": \"work/chat\",\n  \"entries\": [],\n  \"conversation\": []\n}}\n"
    );
    write_session(dir, &id, &body);
    id
}

fn host_with_executor() -> (Host, RecordingExecutor) {
    let host = Host::new();
    let recorder = RecordingExecutor::default();
    host.set_executor(Arc::new(recorder.clone()));
    (host, recorder)
}

#[test]
fn a_non_record_message_is_refused_with_the_source_wording() {
    let dir = temp_data_dir("send-nonrecord");
    let (host, _) = host_with_executor();
    let mut state = common::attached_state();
    let response = call(&host, &dir, &mut state, send_request(json!("hello")));
    assert_eq!(
        failure_text(response),
        "message must contain text smaller than 8 MB."
    );
}

#[test]
fn text_over_8_mib_is_refused() {
    let dir = temp_data_dir("send-bigtext");
    let (host, _) = host_with_executor();
    let mut state = common::attached_state();
    let big = "a".repeat(8 * 1024 * 1024 + 1);
    let response = call(
        &host,
        &dir,
        &mut state,
        send_request(message(&big, json!([]))),
    );
    assert_eq!(
        failure_text(response),
        "message must contain text smaller than 8 MB."
    );
}

#[test]
fn the_image_list_is_required_and_capped_at_eight() {
    let dir = temp_data_dir("send-images");
    let (host, _) = host_with_executor();
    let mut state = common::attached_state();

    // Missing key: not an array under the source's combined check.
    let missing = json!({ "text": "hi" });
    assert_eq!(
        failure_text(call(&host, &dir, &mut state, send_request(missing))),
        "message may contain up to 8 images."
    );

    let nine: Vec<Value> = (0..9)
        .map(|_| json!({ "mediaType": "image/png", "base64": "aGVsbG8=" }))
        .collect();
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            send_request(message("hi", Value::Array(nine)))
        )),
        "message may contain up to 8 images."
    );
}

#[test]
fn each_image_must_be_a_base64_png_record() {
    let dir = temp_data_dir("send-image-shape");
    let (host, _) = host_with_executor();
    let mut state = common::attached_state();

    let wrong_type = json!({ "mediaType": "image/jpeg", "base64": "aGVsbG8=" });
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            send_request(message("hi", json!([wrong_type])))
        )),
        "Only base64 PNG images are supported over this IPC version."
    );

    let not_a_record = json!("aGVsbG8=");
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            send_request(message("hi", json!([not_a_record])))
        )),
        "Only base64 PNG images are supported over this IPC version."
    );
}

/// The source decodes inside `parseQueuedMessage`, so the bytes - not the
/// string - decide whether a send is accepted. Without that, a message
/// carrying a non-PNG payload was accepted and the loss surfaced later as
/// a notice; whitespace inside the client's base64 stays incidental.
#[test]
fn image_bytes_are_validated_before_acceptance() {
    let dir = temp_data_dir("send-image-bytes");
    let session_id = seed_chat(&dir);
    let (host, _) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("load", "session.load", &[("sessionId", json!(session_id))]),
    ));

    let not_png = json!({ "mediaType": "image/png", "base64": "aGVsbG8=" });
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            send_request(message("hi", json!([not_png])))
        )),
        "An attached image is not a valid image/png."
    );

    let spaced = json!({ "mediaType": "image/png", "base64": "iVBO\nRw0KGgo=" });
    assert_eq!(
        success_result(call(
            &host,
            &dir,
            &mut state,
            send_request(message("hi", json!([spaced])))
        )),
        json!({ "accepted": true })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn well_formed_images_ride_the_accepted_turn() {
    let dir = temp_data_dir("send-image-pass");
    let session_id = seed_chat(&dir);
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("load", "session.load", &[("sessionId", json!(session_id))]),
    ));

    use base64::Engine;
    let png = base64::engine::general_purpose::STANDARD
        .encode([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x01, 0x02]);
    let image = json!({ "mediaType": "image/png", "base64": png });
    let response = call(
        &host,
        &dir,
        &mut state,
        send_request(message("with a picture", json!([image]))),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));

    let sent = recorder.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let turn = &sent[0].1;
    assert_eq!(turn.images.len(), 1, "the raw image rides the turn");
    assert_eq!(turn.images[0].media_type, "image/png");
    assert_eq!(turn.images[0].base64, png);
    assert!(
        turn.attachments.is_empty(),
        "decoding and storing happen in the executor, after acceptance"
    );
}

#[test]
fn sending_requires_a_loaded_chat() {
    let dir = temp_data_dir("send-nochat");
    let (host, _) = host_with_executor();
    let mut state = common::attached_state();
    let response = call(
        &host,
        &dir,
        &mut state,
        send_request(message("hi", json!([]))),
    );
    assert_eq!(failure_text(response), "Chat not found.");
}

#[test]
fn an_accepted_send_hands_a_prepared_turn_to_the_executor() {
    let dir = temp_data_dir("send-accept");
    let session_id = seed_chat(&dir);
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    let loaded = call(
        &host,
        &dir,
        &mut state,
        request("load", "session.load", &[("sessionId", json!(session_id))]),
    );
    success_result(loaded);

    let response = call(
        &host,
        &dir,
        &mut state,
        send_request(message("hello there", json!([]))),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));

    let sent = recorder.sent.lock().unwrap();
    assert_eq!(sent.len(), 1, "exactly one turn per accepted send");
    let (handed_over, turn) = &sent[0];
    assert_eq!(handed_over, &session_id);
    assert_eq!(turn.text, "hello there");
    assert_eq!(turn.source, UserEntrySource::Terminal);
    assert_eq!(turn.provider_key, "mock");
    assert_eq!(turn.provider_url.as_deref(), Some("http://127.0.0.1:9/v1"));
    assert_eq!(turn.provider_api_key.as_deref(), Some("sk-test-key"));
    assert_eq!(turn.model, "test-model");
    assert_eq!(turn.workspace_root.as_deref(), Some("work/chat"));
    let system = turn.system.as_ref().expect("the turn carries a system");
    assert!(
        system.contains(&dir.join("MEMORY").display().to_string()),
        "the assembled system names this machine's memory root"
    );
    assert!(
        system.contains("work/chat"),
        "the assembled system names the chat's workspace"
    );
}

// --- session.approve ----------------------------------------------------------

#[test]
fn the_approval_action_validates_and_forwards_through_the_seam() {
    let dir = temp_data_dir("approve-wire");
    let session_id = seed_chat(&dir);
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("load", "session.load", &[("sessionId", json!(session_id))]),
    ));

    // The source's decision words and its accept-immediately answer.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "a1",
            "session.approve",
            &[
                ("decision", json!("allow")),
                ("approvalId", json!("call_1")),
            ],
        ),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));
    assert_eq!(
        recorder.approvals.lock().unwrap().as_slice(),
        [(session_id.to_owned(), "call_1".to_owned(), true)],
        "the seam receives the session, the id and the decision"
    );

    // `deny` resolves false at the queue (dispatch forwards verbatim).
    call(
        &host,
        &dir,
        &mut state,
        request(
            "a2",
            "session.approve",
            &[("decision", json!("deny")), ("approvalId", json!("call_2"))],
        ),
    );
    assert!(!recorder.approvals.lock().unwrap().last().unwrap().2);

    // Both validation sentences, verbatim (daemon-host L3527/L4211).
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "a3",
                "session.approve",
                &[("decision", json!("maybe")), ("approvalId", json!("x"))]
            ),
        )),
        "Approval decision must be allow, deny, or always."
    );
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "a4",
                "session.approve",
                &[("decision", json!("allow")), ("approvalId", json!(""))]
            ),
        )),
        "approvalId must be a non-empty string under 64 bytes."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A member signed in on the local pipe door: the user and member
/// keys are set, but the connection is not remote — ownership is an
/// identity fact, so the pipe door widens nothing.
fn pipe_member_state(user_id: &str) -> DispatchState {
    let mut state = common::bound_state();
    state.set_user(user_id);
    state.set_role("member");
    state.set_capabilities([
        "catalog.read".to_owned(),
        "notifications".to_owned(),
        "self".to_owned(),
        "sessions.read".to_owned(),
        "sessions.write".to_owned(),
        "status.read".to_owned(),
    ]);
    state
}

#[test]
fn a_pipe_signed_in_member_cannot_decide_another_accounts_pending_calls() {
    let dir = temp_data_dir("approve-ownership");
    let session_id = seed_chat(&dir);
    {
        let connection = openbutler_daemon::ledger::open_writable(&dir).unwrap();
        connection
            .execute(
                "INSERT INTO session_owners (session_id, user_id, created_at_ms)
                 VALUES (?1, 'usr-MEMBER-A01', 0)",
                [&session_id],
            )
            .unwrap();
    }
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");

    // B signed in on the pipe door is still only B: the load itself
    // refuses (ownership is an identity fact, not a door fact), so
    // no current session is ever set and no decision can forward.
    let mut b = pipe_member_state("usr-MEMBER-B01");
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut b,
            request("load", "session.load", &[("sessionId", json!(session_id))]),
        )),
        "That session belongs to another account."
    );
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut b,
            request(
                "a1",
                "session.approve",
                &[
                    ("decision", json!("allow")),
                    ("approvalId", json!("call_1"))
                ],
            ),
        )),
        "Chat not found."
    );
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut b,
            request(
                "q1",
                "session.answer",
                &[
                    ("questionId", json!("question-abc")),
                    ("answer", json!("yes"))
                ],
            ),
        )),
        "Chat not found."
    );
    assert!(recorder.approvals.lock().unwrap().is_empty());
    assert!(recorder.answers.lock().unwrap().is_empty());

    // Control: the owner deciding its own pending calls forwards.
    let mut a = pipe_member_state("usr-MEMBER-A01");
    success_result(call(
        &host,
        &dir,
        &mut a,
        request("load", "session.load", &[("sessionId", json!(session_id))]),
    ));
    assert_eq!(
        success_result(call(
            &host,
            &dir,
            &mut a,
            request(
                "a2",
                "session.approve",
                &[
                    ("decision", json!("allow")),
                    ("approvalId", json!("call_1"))
                ],
            ),
        )),
        json!({ "accepted": true })
    );
    assert_eq!(recorder.approvals.lock().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The sibling session-control actions carry the same ownership
/// check as approve/answer: with the victim session current, a
/// different signed-in account cannot send into it, stop it,
/// compact it, steer its queue or pick its model — each refusal
/// lands before the executor seam or any host-global write.
#[test]
fn session_control_siblings_refuse_a_foreign_current_session() {
    let dir = temp_data_dir("control-ownership");
    let session_id = seed_chat(&dir);
    {
        let connection = openbutler_daemon::ledger::open_writable(&dir).unwrap();
        connection
            .execute(
                "INSERT INTO session_owners (session_id, user_id, created_at_ms)
                 VALUES (?1, 'usr-MEMBER-A01', 0)",
                [&session_id],
            )
            .unwrap();
    }
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");

    // The owner loads its session; the account behind the
    // connection then switches (the seam-level shape the handlers
    // must refuse regardless of how current_session was set).
    let mut state = pipe_member_state("usr-MEMBER-A01");
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("load", "session.load", &[("sessionId", json!(session_id))]),
    ));
    state.set_user("usr-MEMBER-B01");

    let not_yours = "That session belongs to another account.";
    for (id, action, pairs) in [
        (
            "s1",
            "session.send",
            vec![("message", json!({ "text": "hi", "images": [] }))],
        ),
        ("s2", "session.stop", vec![]),
        ("s3", "session.compact", vec![]),
        (
            "s4",
            "session.queue",
            vec![
                ("sessionId", json!(session_id.clone())),
                ("messageId", json!("m1")),
                ("queueAction", json!("steer")),
            ],
        ),
        (
            "s5",
            "session.select-model",
            vec![
                ("providerId", json!("mock")),
                ("modelId", json!("test-model")),
            ],
        ),
    ] {
        assert_eq!(
            failure_text(call(&host, &dir, &mut state, request(id, action, &pairs))),
            not_yours,
            "{action}"
        );
    }
    assert!(recorder.sent.lock().unwrap().is_empty(), "no turn spawned");
    assert!(recorder.stops.lock().unwrap().is_empty(), "no turn stopped");

    let _ = std::fs::remove_dir_all(&dir);
}

// --- session.stop --------------------------------------------------------------

#[test]
fn the_stop_action_forwards_to_the_executor() {
    let dir = temp_data_dir("stop-wire");
    let session_id = seed_chat(&dir);
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("l1", "session.load", &[("sessionId", json!(session_id))]),
    ));

    let response = call(&host, &dir, &mut state, request("s1", "session.stop", &[]));
    assert_eq!(success_result(response), json!({ "accepted": true }));
    assert_eq!(
        recorder.stops.lock().unwrap().as_slice(),
        [session_id.as_str()],
        "the seam receives the chat's session id"
    );

    // Without a chat there is nothing to stop: the action refuses
    // instead of claiming an acceptance that never landed.
    let mut state = common::attached_state();
    let response = call(&host, &dir, &mut state, request("s2", "session.stop", &[]));
    assert_eq!(failure_text(response), "Chat not found.");

    // keepQueue/holdQueue are `=== true` checks in the source — no
    // validation, any other value simply reads as false (L3552).
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("l2", "session.load", &[("sessionId", json!(session_id))]),
    ));
    let response = call(
        &host,
        &dir,
        &mut state,
        request("s3", "session.stop", &[("keepQueue", json!("yes"))]),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));
    assert_eq!(recorder.stops.lock().unwrap().len(), 2, "it still stops");

    let _ = std::fs::remove_dir_all(&dir);
}

// --- session.answer -----------------------------------------------------------

#[test]
fn the_answer_action_validates_and_forwards_through_the_seam() {
    let dir = temp_data_dir("answer-wire");
    let session_id = seed_chat(&dir);
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("l1", "session.load", &[("sessionId", json!(session_id))]),
    ));

    // The source's shapes (daemon-host L3532-3544): accept immediately,
    // hand the answer to the seam.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "q1",
            "session.answer",
            &[
                ("questionId", json!("question-abc")),
                ("answer", json!("yes")),
            ],
        ),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));
    assert_eq!(
        recorder.answers.lock().unwrap().as_slice(),
        [(
            session_id.clone(),
            "question-abc".to_owned(),
            Some("yes".to_owned())
        )],
        "the seam receives session, question id and answer"
    );

    // `null` dismisses the question (valid, distinct from a bad shape).
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "q2",
            "session.answer",
            &[
                ("questionId", json!("question-abc")),
                ("answer", json!(null)),
            ],
        ),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));
    assert_eq!(recorder.answers.lock().unwrap().last().unwrap().2, None);

    // Validation sentences, verbatim.
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "q3",
                "session.answer",
                &[("questionId", json!("")), ("answer", json!("x")),],
            ),
        )),
        "questionId must be a non-empty string under 64 bytes."
    );
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "q4",
                "session.answer",
                &[("questionId", json!("q")), ("answer", json!(42)),],
            ),
        )),
        "answer must be a string or null."
    );
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "q5",
                "session.answer",
                &[
                    ("questionId", json!("q")),
                    ("answer", json!("x".repeat(10_001))),
                ],
            ),
        )),
        "answer must be at most 10000 characters."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The control actions answer `accepted` only when the seam applied
/// the work: a stale id and a missing runner are refusals with their
/// own sentences (the 1B decision — no more accepted-for-nothing).
#[test]
fn a_stale_or_runnerless_control_action_is_refused_not_accepted() {
    let dir = temp_data_dir("control-refused");
    let session_id = seed_chat(&dir);
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("l1", "session.load", &[("sessionId", json!(session_id))]),
    ));

    *recorder.approve_outcome.lock().unwrap() = ControlOutcome::StaleId;
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "a1",
                "session.approve",
                &[("decision", json!("allow")), ("approvalId", json!("stale"))],
            ),
        )),
        "No pending approval matches that id."
    );

    *recorder.answer_outcome.lock().unwrap() = ControlOutcome::StaleId;
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "q1",
                "session.answer",
                &[("questionId", json!("stale")), ("answer", json!("yes"))],
            ),
        )),
        "No pending question matches that id."
    );

    *recorder.stop_outcome.lock().unwrap() = ControlOutcome::NoRunner;
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request("s1", "session.stop", &[]),
        )),
        "There is no running task for this chat."
    );

    *recorder.approve_outcome.lock().unwrap() = ControlOutcome::NoRunner;
    assert_eq!(
        failure_text(call(
            &host,
            &dir,
            &mut state,
            request(
                "a2",
                "session.approve",
                &[
                    ("decision", json!("allow")),
                    ("approvalId", json!("call_1"))
                ],
            ),
        )),
        "There is no running task for this chat."
    );

    // Applied still answers accepted, exactly as before.
    *recorder.stop_outcome.lock().unwrap() = ControlOutcome::Applied;
    assert_eq!(
        success_result(call(
            &host,
            &dir,
            &mut state,
            request("s2", "session.stop", &[]),
        )),
        json!({ "accepted": true })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A chat whose provider came from the catalog: the id is the catalog's
/// own, the npm is the family the sidecar speaks.
fn seed_catalog_chat(dir: &Path, provider_id: &str, npm: &str) -> String {
    std::fs::write(
        dir.join("settings.yaml"),
        format!(
            "providers:\n  {provider_id}:\n    enabled: true\n    npm: '{npm}'\n    url: http://127.0.0.1:9/v1\n"
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!("providers:\n  {provider_id}:\n    keys:\n      - sk-test-key\n"),
    )
    .unwrap();
    let id = session_id(7);
    let body = format!(
        "{{\n  \"version\": 1,\n  \"id\": \"{id}\",\n  \"title\": \"catalog chat\",\n  \"createdAt\": \"2026-11-17T00:00:00.000Z\",\n  \"updatedAt\": \"2026-11-17T00:00:00.000Z\",\n  \"providerId\": \"{provider_id}\",\n  \"modelId\": \"test-model\",\n  \"workspaceRoot\": \"work/chat\",\n  \"entries\": [],\n  \"conversation\": []\n}}\n"
    );
    write_session(dir, &id, &body);
    id
}

#[test]
fn a_catalog_provider_reaches_the_sidecar_as_its_npm_family() {
    let dir = temp_data_dir("send-npm-key");
    let session_id = seed_catalog_chat(&dir, "stepfun-ai", "@ai-sdk/openai-compatible");
    let (host, recorder) = host_with_executor();
    host.reload_settings(&dir).expect("settings load");
    let mut state = common::attached_state();
    success_result(call(
        &host,
        &dir,
        &mut state,
        request("load", "session.load", &[("sessionId", json!(session_id))]),
    ));
    let response = call(
        &host,
        &dir,
        &mut state,
        send_request(message("hello", json!([]))),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));
    let sent = recorder.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].1.provider_key, "openai-compatible",
        "the catalog id never reaches the sidecar; its npm family does"
    );
}
