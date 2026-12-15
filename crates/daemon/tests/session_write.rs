//! `session.new` / `session.flush` / `session.add-entry` and the three
//! `runtime.save-*` preference arms at the dispatch surface — the
//! disk-side chat mutations.
//!
//! Source: legacy `daemon-host.ts` L3643-3702 (all six arms) and
//! `parseSessionEntry` L4127 (read 2026-11-18), `agent-session.ts`
//! `addEntry` (L741), `flushSave` (L734), `setReasoningPreference`
//! (L1178); `runtime.save-approval-mode` persists machine-wide through
//! the settings store (`applyApprovalMode(mode, true)`).
//!
//! One documented adaptation: this build has no background save queue —
//! each mutation writes synchronously, so failures surface at the arm
//! instead of being deferred to `sessionSaveError`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;
use std::sync::{Arc, Barrier, Mutex};

use common::{pretty_session, session_id, temp_data_dir, with_binding, write_session};
use openbutler_daemon::agent::{TurnExecutor, TurnRequest};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_protocol::{DaemonRequest, DaemonResponse};
use serde_json::{Value, json};

/// The seam's test double: busy on demand.
#[derive(Clone, Default)]
struct RecordingExecutor {
    busy: Arc<Mutex<bool>>,
}

impl TurnExecutor for RecordingExecutor {
    fn spawn_turn(self: Arc<Self>, _session_id: String, _request: TurnRequest) {}

    fn approve(
        &self,
        _session_id: &str,
        _approval_id: &str,
        _approved: bool,
    ) -> openbutler_daemon::agent::ControlOutcome {
        openbutler_daemon::agent::ControlOutcome::Applied
    }

    fn stop(
        &self,
        _session_id: &str,
        _keep_queue: bool,
    ) -> openbutler_daemon::agent::ControlOutcome {
        openbutler_daemon::agent::ControlOutcome::Applied
    }

    fn manage_queue(
        &self,
        _session_id: &str,
        _message_id: &str,
        _action: openbutler_daemon::agent::QueueAction,
    ) -> Result<(), String> {
        Ok(())
    }

    fn answer(
        &self,
        _session_id: &str,
        _question_id: &str,
        _answer: Option<String>,
    ) -> openbutler_daemon::agent::ControlOutcome {
        openbutler_daemon::agent::ControlOutcome::Applied
    }

    fn is_busy(&self, _session_id: &str) -> bool {
        *self.busy.lock().unwrap()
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
}

/// A sink that accepts every frame: the snapshot-event gate requires
/// one, exactly like a live connection has.
struct AcceptSink;

impl openbutler_daemon::dispatch::fanout::EventSink for AcceptSink {
    fn try_send(&self, _frame: Vec<u8>) -> bool {
        true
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

/// The saved record as raw JSON (the store is the whole truth): the meta
/// flattened at the front, exactly the shape the file carried.
fn read_record(dir: &Path, id: &str) -> Value {
    let record = openbutler_daemon::state::load_session(dir, id)
        .unwrap_or_else(|| panic!("record {id} is missing from the store"));
    let mut document = serde_json::to_value(&record.meta).expect("meta serialises");
    let object = document.as_object_mut().expect("meta is an object");
    object.insert(
        "entries".to_owned(),
        serde_json::to_value(&record.entries).expect("entries serialise"),
    );
    object.insert(
        "conversation".to_owned(),
        serde_json::to_value(&record.conversation).expect("conversation serialises"),
    );
    if let Some(archive) = &record.conversation_archive {
        object.insert(
            "conversationArchive".to_owned(),
            serde_json::to_value(archive).expect("archive serialises"),
        );
    }
    document
}

/// Loads an existing chat so the connection has a current session.
fn load_chat(host: &Host, dir: &Path, state: &mut DispatchState, id: &str) {
    let response = call(
        host,
        dir,
        state,
        request("1", "session.load", &[("sessionId", json!(id))]),
    );
    success_result(response);
}

#[test]
fn new_refuses_while_the_current_chat_runs() {
    let dir = temp_data_dir("sw-new-busy");
    let host = Host::new();
    let executor = RecordingExecutor::default();
    *executor.busy.lock().unwrap() = true;
    host.set_executor(Arc::new(executor));
    let mut state = common::attached_state();
    let id = session_id(1);
    write_session(&dir, &id, &pretty_session(&id, None, "Busy chat", true));
    load_chat(&host, &dir, &mut state, &id);

    let response = call(&host, &dir, &mut state, request("1", "session.new", &[]));
    assert_eq!(
        failure_text(response),
        "Wait for the current run before creating a new chat."
    );
}

#[test]
fn new_creates_an_invisible_draft_and_points_the_connection_at_it() {
    let dir = temp_data_dir("sw-new-ok");
    let host = Host::new();
    let mut state = common::attached_state();
    state.set_sink(Arc::new(AcceptSink));

    let response = call(&host, &dir, &mut state, request("1", "session.new", &[]));
    assert_eq!(success_result(response), json!({ "accepted": true }));

    let id = state
        .current_session()
        .expect("the connection now has a chat")
        .to_owned();
    let record = read_record(&dir, &id);
    assert_eq!(record["version"], 1);
    assert_eq!(record["title"], "New session");
    assert_eq!(record["entries"], json!([]));
    assert!(record["keyPositions"].is_object());

    // A draft never appears in the list (list.rs drops records without a
    // user message) — the same user-visible rule as an unsaved controller.
    let listed = success_result(call(
        &host,
        &dir,
        &mut state,
        request("2", "session.list", &[]),
    ));
    let ids: Vec<String> = listed["chats"]
        .as_array()
        .map(|chats| {
            chats
                .iter()
                .map(|chat| chat["id"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        !ids.contains(&id),
        "draft must stay out of the list: {ids:?}"
    );

    // The attach snapshot event rides behind the answer (L1459).
    assert_eq!(state.take_pending_events().len(), 1);
}

#[test]
fn new_rejects_a_non_string_project_id() {
    let dir = temp_data_dir("sw-new-proj");
    let host = Host::new();
    let mut state = common::attached_state();

    let response = call(
        &host,
        &dir,
        &mut state,
        request("1", "session.new", &[("projectId", json!(7))]),
    );
    assert_eq!(failure_text(response), "Invalid project ID.");

    // A string (or null) is accepted; projects are not implemented in this
    // build, so a valid id is carried and ignored.
    let response = call(
        &host,
        &dir,
        &mut state,
        request("2", "session.new", &[("projectId", json!("proj-1"))]),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));
}

/// The project registry was removed with its feature: the action itself
/// is gone from the catalog, so the router's fixed unknown-action answer
/// is what a caller now sees (pin of the removal, not an open door).
#[test]
fn select_project_is_no_longer_an_action() {
    let dir = temp_data_dir("sw-no-proj");
    let host = Host::new();
    let mut state = common::attached_state();

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "session.select-project",
            &[("sessionId", json!("ses-000000001"))],
        ),
    );
    assert_eq!(
        failure_text(response),
        "Unknown IPC action: session.select-project"
    );
}

#[test]
fn add_entry_needs_an_open_chat() {
    let dir = temp_data_dir("sw-entry-open");
    let host = Host::new();
    let mut state = common::attached_state();

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "session.add-entry",
            &[("entry", json!({ "kind": "notice", "text": "hi" }))],
        ),
    );
    assert_eq!(failure_text(response), "Chat not found.");
}

#[test]
fn add_entry_rejects_malformed_entries_with_the_source_messages() {
    let dir = temp_data_dir("sw-entry-bad");
    let host = Host::new();
    let mut state = common::attached_state();
    let id = session_id(2);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));
    load_chat(&host, &dir, &mut state, &id);

    let cases: [(&str, Value, &str); 4] = [
        ("not-a-record", json!(42), "Session entry is invalid."),
        (
            "tool-without-result",
            json!({ "kind": "tool" }),
            "Tool session entry is invalid.",
        ),
        (
            "user-without-text",
            json!({ "kind": "user" }),
            "User session entry is invalid.",
        ),
        (
            "unsupported-kind",
            json!({ "kind": "divider" }),
            "Session entry kind is not supported.",
        ),
    ];
    for (name, entry, expected) in cases {
        let response = call(
            &host,
            &dir,
            &mut state,
            request("1", "session.add-entry", &[("entry", entry)]),
        );
        assert_eq!(failure_text(response), expected, "case {name}");
    }
}

#[test]
fn add_entry_appends_a_notice_immediately() {
    let dir = temp_data_dir("sw-entry-notice");
    let host = Host::new();
    let mut state = common::attached_state();
    let id = session_id(3);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));
    load_chat(&host, &dir, &mut state, &id);

    let entry = json!({
        "kind": "notice",
        "text": "slash output",
        "detail": "d".repeat(3000),
        "tone": "warn",
    });
    let response = call(
        &host,
        &dir,
        &mut state,
        request("1", "session.add-entry", &[("entry", entry)]),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));

    let record = read_record(&dir, &id);
    let entries = record["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "the notice lands on disk immediately");
    let notice = entries.last().unwrap();
    assert_eq!(notice["kind"], "notice");
    assert_eq!(notice["text"], "slash output");
    assert_eq!(
        notice["detail"].as_str().unwrap().chars().count(),
        2000,
        "detail is sliced to 2000 like the source"
    );
    assert_eq!(notice["tone"], "warn");
    assert!(notice["at"].is_i64(), "the entry is stamped");
    assert!(
        notice.get("turnId").is_none(),
        "no active turn on this path"
    );
}

#[test]
fn concurrent_add_entry_requests_preserve_every_success() {
    const COUNT: usize = 40;
    let dir = temp_data_dir("sw-entry-concurrent");
    let host = Arc::new(Host::new());
    let id = session_id(40);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));
    let barrier = Arc::new(Barrier::new(COUNT));
    let mut workers = Vec::new();
    for index in 0..COUNT {
        let host = Arc::clone(&host);
        let dir = dir.clone();
        let id = id.clone();
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            let mut state = common::attached_state();
            load_chat(&host, &dir, &mut state, &id);
            barrier.wait();
            let response = call(
                &host,
                &dir,
                &mut state,
                request(
                    &format!("entry-{index}"),
                    "session.add-entry",
                    &[(
                        "entry",
                        json!({ "kind": "notice", "text": format!("parallel-{index}") }),
                    )],
                ),
            );
            (index, response)
        }));
    }
    let mut failures = Vec::new();
    for worker in workers {
        let (index, response) = worker.join().expect("add-entry worker");
        if !matches!(response, DaemonResponse::Success { .. }) {
            failures.push((index, response));
        }
    }
    assert!(
        failures.is_empty(),
        "successful requests failed: {failures:?}"
    );

    let record = read_record(&dir, &id);
    let entries = record["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), COUNT + 1, "no successful append was lost");
    for index in 0..COUNT {
        let expected = format!("parallel-{index}");
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry["text"].as_str() == Some(expected.as_str()))
                .count(),
            1,
            "entry {index} must be stored exactly once"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn add_entry_gates_everything_but_notices_on_a_view_only_chat() {
    let dir = temp_data_dir("sw-entry-view");
    let host = Host::new();
    let mut state = common::attached_state();
    let id = session_id(4);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));
    load_chat(&host, &dir, &mut state, &id);
    state.read_only = true;

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "session.add-entry",
            &[("entry", json!({ "kind": "user", "text": "not allowed" }))],
        ),
    );
    assert_eq!(
        failure_text(response),
        "This subagent session is view-only."
    );

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "2",
            "session.add-entry",
            &[(
                "entry",
                json!({ "kind": "notice", "text": "viewer warning" }),
            )],
        ),
    );
    assert_eq!(success_result(response), json!({ "accepted": true }));
}

#[test]
fn save_reasoning_persists_with_the_chat() {
    let dir = temp_data_dir("sw-reasoning");
    let host = Host::new();
    let mut state = common::attached_state();
    let id = session_id(5);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));
    load_chat(&host, &dir, &mut state, &id);

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "runtime.save-reasoning",
            &[("variantId", json!("high"))],
        ),
    );
    assert_eq!(success_result(response), json!({ "saved": true }));
    let record = read_record(&dir, &id);
    assert_eq!(record["reasoning"], json!("high"));

    // Same value: a no-op — nothing is rewritten (updatedAt stays put).
    let before = record["updatedAt"].clone();
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "2",
            "runtime.save-reasoning",
            &[("variantId", json!("high"))],
        ),
    );
    assert_eq!(success_result(response), json!({ "saved": true }));
    let record = read_record(&dir, &id);
    assert_eq!(record["updatedAt"], before, "same value writes nothing");
}

#[test]
fn save_reasoning_validates_the_variant_id() {
    let dir = temp_data_dir("sw-reasoning-bad");
    let host = Host::new();
    let mut state = common::attached_state();
    let id = session_id(6);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));
    load_chat(&host, &dir, &mut state, &id);

    let response = call(
        &host,
        &dir,
        &mut state,
        request("1", "runtime.save-reasoning", &[("variantId", json!(42))]),
    );
    assert_eq!(
        failure_text(response),
        "variantId must be a non-empty string under 256 bytes."
    );
}

#[test]
fn save_show_reasoning_toggles_with_the_chat() {
    let dir = temp_data_dir("sw-show");
    let host = Host::new();
    let mut state = common::attached_state();
    let id = session_id(7);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));
    load_chat(&host, &dir, &mut state, &id);

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "runtime.save-show-reasoning",
            &[("visible", json!("yes"))],
        ),
    );
    assert_eq!(failure_text(response), "visible must be a boolean.");

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "2",
            "runtime.save-show-reasoning",
            &[("visible", json!(false))],
        ),
    );
    assert_eq!(success_result(response), json!({ "saved": true }));
    let record = read_record(&dir, &id);
    assert_eq!(record["showReasoning"], json!(false));
}

#[test]
fn save_policy_stores_the_callers_seed_axes() {
    use openbutler_daemon::auth::UserStore;
    use openbutler_daemon::settings::{ApprovalsReviewer, PolicySeed, SandboxMode};

    let dir = temp_data_dir("sw-policy");
    std::fs::write(dir.join("settings.yaml"), "approvalMode: workspace\n").unwrap();
    let store = UserStore::new(&dir);
    let admin = store.create("owner", "correct horse battery").unwrap();
    let host = Host::new();
    host.reload_settings(&dir).unwrap();
    let mut state = account_state(&store, &admin.id);

    // The closed axis set refuses with the protocol sentence.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "runtime.save-policy",
            &[("sandboxMode", json!("chaos"))],
        ),
    );
    assert_eq!(
        failure_text(response),
        "sandboxMode must be read-only, workspace-write, or danger-full-access."
    );

    // A bare call writes nothing and answers the current seed.
    let response = call(
        &host,
        &dir,
        &mut state,
        request("2", "runtime.save-policy", &[]),
    );
    assert_eq!(
        success_result(response),
        json!({ "sandboxMode": null, "approvalPolicy": null, "approvalsReviewer": null })
    );

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "3",
            "runtime.save-policy",
            &[
                ("sandboxMode", json!("danger-full-access")),
                ("approvalPolicy", json!("never")),
                ("approvalsReviewer", json!("auto-review")),
            ],
        ),
    );
    assert_eq!(
        success_result(response),
        json!({
            "sandboxMode": "danger-full-access",
            "approvalPolicy": "never",
            "approvalsReviewer": "auto-review",
        })
    );

    assert_eq!(
        store.policy_seed(&admin.id).unwrap(),
        PolicySeed {
            sandbox_mode: Some(SandboxMode::DangerFullAccess),
            approval_policy: Some(openbutler_daemon::settings::ApprovalPolicy::Never),
            approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        },
        "the caller's own row carries the seed axes"
    );
    let yaml = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(
        yaml.contains("approvalMode: workspace") && !yaml.contains("danger-full-access"),
        "the host seed is untouched: {yaml}"
    );
}

/// A signed-in account's state, loaded the way admission loads it:
/// remote door, account from the store, keys from the role rows.
fn account_state(store: &openbutler_daemon::auth::UserStore, user_id: &str) -> DispatchState {
    let mut state = DispatchState::new();
    state.set_remote(true);
    state.set_user(user_id);
    state.binding_key = Some(common::WORKSPACE_KEY.to_owned());
    let (role, caps) = store.role_and_capabilities(user_id).unwrap();
    state.set_role(&role);
    state.set_capabilities(caps);
    state
}

/// A signed-in member's state (the member caps are the point of the
/// tests below, so pin them here).
fn member_state(store: &openbutler_daemon::auth::UserStore, member_id: &str) -> DispatchState {
    let state = account_state(store, member_id);
    assert_eq!(state.role(), "member");
    state
}

/// The runtime door scoped by caller: a member's save lands only in
/// its own seed row — the host seed and the live copy stay exactly
/// as the host owner left them.
#[test]
fn a_member_saves_only_its_own_policy_seed() {
    use openbutler_daemon::auth::UserStore;
    use openbutler_daemon::settings::{PolicySeed, SandboxMode};

    let dir = temp_data_dir("sw-policy-member");
    std::fs::write(dir.join("settings.yaml"), "approvalMode: workspace\n").unwrap();
    let store = UserStore::new(&dir);
    let owner = store.create("owner", "correct horse battery").unwrap();
    store.add("guest", "member password 1", "member").unwrap();
    let member_id = store
        .verify("guest", "member password 1")
        .unwrap()
        .expect("member id");

    let host = Host::new();
    host.reload_settings(&dir).unwrap();
    let mut state = member_state(&store, &member_id);

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "runtime.save-policy",
            &[("sandboxMode", json!("danger-full-access"))],
        ),
    );
    assert_eq!(
        success_result(response),
        json!({
            "sandboxMode": "danger-full-access",
            "approvalPolicy": null,
            "approvalsReviewer": null,
        })
    );

    assert_eq!(
        store.policy_seed(&member_id).unwrap(),
        PolicySeed {
            sandbox_mode: Some(SandboxMode::DangerFullAccess),
            approval_policy: None,
            approvals_reviewer: None,
        },
        "the seed landed on the member's own row, one axis only"
    );
    assert_eq!(
        store.policy_seed(&owner.id).unwrap(),
        PolicySeed::default(),
        "the owner's row is untouched"
    );
    let yaml = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(
        yaml.contains("approvalMode: workspace") && !yaml.contains("danger-full-access"),
        "the host seed is untouched: {yaml}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The account-less door finds no row to write: the host seed moves
/// only through the admin `settings.set-policy` door.
#[test]
fn an_accountless_caller_cannot_save_a_policy_seed() {
    let dir = temp_data_dir("sw-policy-accountless");
    std::fs::write(dir.join("settings.yaml"), "approvalMode: workspace\n").unwrap();
    let host = Host::new();
    host.reload_settings(&dir).unwrap();

    // Remote door, the action's own key, a binding - everything but
    // an account.
    let mut state = DispatchState::new();
    state.set_remote(true);
    state.binding_key = Some(common::WORKSPACE_KEY.to_owned());
    state.set_capabilities(["sessions.write".to_owned()]);

    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "runtime.save-policy",
            &[
                ("sandboxMode", json!("danger-full-access")),
                ("bindingKey", json!(common::WORKSPACE_KEY)),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "Could not save the policy: no such account."
    );
    let yaml = std::fs::read_to_string(dir.join("settings.yaml")).unwrap();
    assert!(
        yaml.contains("approvalMode: workspace") && !yaml.contains("danger-full-access"),
        "the host seed is untouched: {yaml}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `session.set-policy` stamps only the provided axes onto the
/// stored record, immediately, for the attached session or an
/// owned named one — and refuses a session the caller does not own.
#[test]
fn session_set_policy_stamps_only_the_provided_axes() {
    use openbutler_daemon::auth::UserStore;

    let dir = temp_data_dir("sw-session-policy");
    let store = UserStore::new(&dir);
    store.create("owner", "correct horse battery").unwrap();
    store.add("guest", "member password 1", "member").unwrap();
    let member_id = store
        .verify("guest", "member password 1")
        .unwrap()
        .expect("member id");

    let host = Host::new();
    let mut state = member_state(&store, &member_id);
    let id = session_id(43);
    write_session(&dir, &id, &pretty_session(&id, None, "member chat", true));
    let conn = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    conn.execute(
        "INSERT INTO session_owners (session_id, user_id, created_at_ms) VALUES (?1, ?2, 0)",
        rusqlite::params![id, member_id],
    )
    .unwrap();
    drop(conn);
    let foreign_id = session_id(44);

    // Attached session, one axis: the others stay absent.
    load_chat(&host, &dir, &mut state, &id);
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "1",
            "session.set-policy",
            &[("sandboxMode", json!("danger-full-access"))],
        ),
    );
    assert_eq!(
        success_result(response),
        json!({
            "sessionId": id,
            "sandboxMode": "danger-full-access",
            "approvalPolicy": null,
            "approvalsReviewer": null,
        })
    );
    let record = read_record(&dir, &id);
    assert_eq!(record["sandboxMode"], json!("danger-full-access"));
    assert!(record.get("approvalPolicy").is_none_or(|v| v.is_null()));
    // The denormalized mirror column rides the same write.
    let conn = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    let mirror: Option<String> = conn
        .query_row(
            "SELECT sandbox_mode FROM openbutler_sessions WHERE session_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mirror.as_deref(), Some("danger-full-access"));
    drop(conn);

    // A second axis by explicit (owned) id: the first stamp stands.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "2",
            "session.set-policy",
            &[("sessionId", json!(id)), ("approvalPolicy", json!("never"))],
        ),
    );
    assert_eq!(
        success_result(response),
        json!({
            "sessionId": id,
            "sandboxMode": "danger-full-access",
            "approvalPolicy": "never",
            "approvalsReviewer": null,
        })
    );

    // Another account's session is not the caller's to stamp.
    let response = call(
        &host,
        &dir,
        &mut state,
        request(
            "3",
            "session.set-policy",
            &[
                ("sessionId", json!(foreign_id)),
                ("sandboxMode", json!("read-only")),
            ],
        ),
    );
    assert_eq!(
        failure_text(response),
        "That session belongs to another account."
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Resolution end to end, stamp-wins per axis: host seed under the
/// account seed under the session stamp. Nothing clamps — a danger
/// account seed binds under a workspace host, and a read-only stamp
/// axis binds over both, leaving the other axes to the seeds below.
#[test]
fn turn_context_resolves_stamp_over_account_over_host_per_axis() {
    use openbutler_daemon::agent::context::resolve_turn_context;
    use openbutler_daemon::auth::UserStore;
    use openbutler_daemon::settings::{
        ApprovalPolicy, ApprovalsReviewer, PolicySeed, PolicyTriple, SandboxMode,
    };

    let dir = temp_data_dir("sw-policy-resolution");
    std::fs::write(
        dir.join("settings.yaml"),
        "sandboxMode: workspace-write\napprovalPolicy: on-request\napprovalsReviewer: auto-review\n",
    )
    .unwrap();
    let store = UserStore::new(&dir);
    store.create("owner", "correct horse battery").unwrap();
    store.add("guest", "member password 1", "member").unwrap();
    let member_id = store
        .verify("guest", "member password 1")
        .unwrap()
        .expect("member id");

    // One session owned by the member, unstamped.
    let chat_id = session_id(41);
    write_session(
        &dir,
        &chat_id,
        &pretty_session(&chat_id, None, "member chat", true),
    );
    let conn = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    conn.execute(
        "INSERT INTO session_owners (session_id, user_id, created_at_ms) VALUES (?1, ?2, 0)",
        rusqlite::params![chat_id, member_id],
    )
    .unwrap();
    drop(conn);
    let meta = openbutler_daemon::state::load_session(&dir, &chat_id)
        .expect("seeded record")
        .meta;

    let host = Host::new();
    host.reload_settings(&dir).unwrap();
    // Resolution refuses a keyless provider up front; enroll the
    // fixture provider's key so the resolution under test resolves.
    let mut key_store = openbutler_daemon::keys::backend(&dir);
    key_store
        .set(
            &openbutler_daemon::keys::account::provider_key("test-provider", 0),
            "sk-test",
        )
        .unwrap();
    let effective = |meta: &openbutler_protocol::session::SessionMeta| {
        resolve_turn_context(&host, &dir, meta).unwrap().policy
    };

    assert_eq!(
        effective(&meta),
        PolicyTriple {
            sandbox_mode: SandboxMode::WorkspaceWrite,
            approval_policy: ApprovalPolicy::OnRequest,
            approvals_reviewer: ApprovalsReviewer::AutoReview,
        },
        "no seed, no stamp: the host seed speaks"
    );

    // The account seed binds over the host seed axis by axis — a
    // danger seed under a workspace host is NOT clamped.
    store
        .set_policy_seed(
            &member_id,
            PolicySeed {
                sandbox_mode: Some(SandboxMode::DangerFullAccess),
                approval_policy: Some(ApprovalPolicy::Never),
                approvals_reviewer: None,
            },
        )
        .unwrap();
    assert_eq!(
        effective(&meta),
        PolicyTriple {
            sandbox_mode: SandboxMode::DangerFullAccess,
            approval_policy: ApprovalPolicy::Never,
            approvals_reviewer: ApprovalsReviewer::AutoReview,
        },
        "the account seed wins its axes; the host keeps the reviewer"
    );

    // The stamp wins over both, axis by axis: stamping only the
    // sandbox leaves the account's never and the host's reviewer.
    let mut stamped = meta.clone();
    stamped.sandbox_mode = Some(openbutler_protocol::runtime::SandboxMode::ReadOnly);
    assert_eq!(
        effective(&stamped),
        PolicyTriple {
            sandbox_mode: SandboxMode::ReadOnly,
            approval_policy: ApprovalPolicy::Never,
            approvals_reviewer: ApprovalsReviewer::AutoReview,
        },
        "the stamp's axis wins; absent axes fall through the seeds"
    );

    // And a fresh draft stamps the resolved seed triple at birth:
    // same seeds, no stamp yet — danger + never + host reviewer.
    let mut member = member_state(&store, &member_id);
    let response = call(&host, &dir, &mut member, request("n", "session.new", &[]));
    success_result(response);
    let fresh_id = member
        .current_session()
        .expect("the connection points at the fresh chat")
        .to_owned();
    let record = read_record(&dir, &fresh_id);
    assert_eq!(record["sandboxMode"], json!("danger-full-access"));
    assert_eq!(record["approvalPolicy"], json!("never"));
    assert_eq!(record["approvalsReviewer"], json!("auto-review"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flush_passes_for_an_open_chat_and_reports_a_missing_one() {
    let dir = temp_data_dir("sw-flush");
    let host = Host::new();
    let mut state = common::attached_state();
    let id = session_id(8);
    write_session(&dir, &id, &pretty_session(&id, None, "Chat", true));

    let response = call(&host, &dir, &mut state, request("1", "session.flush", &[]));
    assert_eq!(failure_text(response), "Chat not found.");

    load_chat(&host, &dir, &mut state, &id);
    let response = call(&host, &dir, &mut state, request("2", "session.flush", &[]));
    assert_eq!(success_result(response), json!({ "saved": true }));
}

#[test]
fn session_new_stamps_the_owning_account_on_every_chat() {
    let dir = temp_data_dir("session-owner-stamp");
    let host = Host::new();

    // A signed-in connection creates a chat: the stamp ties it to the
    // account — the row member scoping will filter on later.
    let mut first = common::attached_state();
    first.set_user("usr-ACCOUNT11");
    let response = call(&host, &dir, &mut first, request("1", "session.new", &[]));
    success_result(response);
    let owned_first = first
        .current_session()
        .expect("the connection points at the chat")
        .to_owned();

    // A second account's chat is owned by it too: the gate refuses the
    // session surface to a connection that never signed in, so no chat
    // can exist without an owner to scope it.
    let mut second = common::attached_state();
    second.set_user("usr-ACCOUNT22");
    let response = call(&host, &dir, &mut second, request("2", "session.new", &[]));
    success_result(response);
    let owned_second = second
        .current_session()
        .expect("the connection points at the chat")
        .to_owned();

    let connection = rusqlite::Connection::open(dir.join("openbutler.db")).unwrap();
    let mut rows: Vec<(String, String)> = {
        let mut statement = connection
            .prepare("SELECT session_id, user_id FROM session_owners")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    };
    drop(connection);
    rows.sort();
    let mut expected = vec![
        (owned_first, "usr-ACCOUNT11".to_owned()),
        (owned_second, "usr-ACCOUNT22".to_owned()),
    ];
    expected.sort();
    assert_eq!(
        rows, expected,
        "every chat is owned by the account that created it"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
