//! The status surface at the wire: the screen composes only facts each
//! side owns — the host's own rows, the asking connection's identity,
//! the attached list — while the keys, the inbox count and the attached
//! array ride in the JSON answer the host computes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_protocol::{DaemonRequest, DaemonResponse};

mod common;

use common::{bound_state, temp_data_dir};
use openbutler_daemon::dispatch::clients::Door;
use openbutler_daemon::dispatch::fanout::{EventSink, SharedSink};
use openbutler_daemon::dispatch::{DispatchState, Host};

/// A sink that accepts every frame: roster filler for the screen tests.
#[derive(Default)]
struct QuietSink;

impl EventSink for QuietSink {
    fn try_send(&self, _frame: Vec<u8>) -> bool {
        true
    }
}

fn quiet_sink() -> SharedSink {
    std::sync::Arc::new(QuietSink)
}

fn status_payload(data_dir: &std::path::Path, client_version: Option<&str>) -> serde_json::Value {
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new("t-1", "status");
    if let Some(version) = client_version {
        request
            .payload
            .insert("clientVersion".to_owned(), serde_json::json!(version));
    }
    let response = openbutler_daemon::dispatch::handle(&host, data_dir, &mut state, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    result
}

fn status_payload_with_actions(
    data_dir: &std::path::Path,
    client_version: Option<&str>,
    actions: Option<serde_json::Value>,
) -> serde_json::Value {
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new("t-1", "status");
    if let Some(version) = client_version {
        request
            .payload
            .insert("clientVersion".to_owned(), serde_json::json!(version));
    }
    if let Some(actions) = actions {
        request.payload.insert("actions".to_owned(), actions);
    }
    let response = openbutler_daemon::dispatch::handle(&host, data_dir, &mut state, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    result
}
fn lines_of(payload: &serde_json::Value) -> Vec<String> {
    payload["lines"]
        .as_array()
        .expect("status carries lines")
        .iter()
        .map(|line| line["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The screen never renders the keys or the skew: they stay in the JSON
/// answer the host computes, and no line tells a client to update.
#[test]
fn the_screen_keeps_the_keys_and_the_skew_out_of_the_lines() {
    let dir = temp_data_dir("status-current");
    let payload = status_payload(&dir, Some(env!("CARGO_PKG_VERSION")));
    let lines = lines_of(&payload);
    assert!(
        !lines.iter().any(|line| line.contains("capabilities:")),
        "the keys ride in the payload, not on the screen: {lines:?}"
    );
    assert!(
        payload["capabilities"].is_array(),
        "the key list still travels as JSON"
    );
    assert!(
        !lines.iter().any(|line| line.contains(" / client ")),
        "no skew line at all: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("update your client")),
        "no command tone on a current client: {lines:?}"
    );
}

/// An older client hears no skew line either: the version rows left the
/// composed screen, so nothing on it compares builds.
#[test]
fn an_older_client_hears_no_skew_line() {
    let dir = temp_data_dir("status-skew");
    let lines = lines_of(&status_payload(&dir, Some("0.0.12")));
    assert!(
        !lines.iter().any(|line| line.contains(" / client ")),
        "the skew row is gone from the screen: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("update your client")),
        "informational only, and now not even that: {lines:?}"
    );
}

/// A legacy client that states no version hears nothing extra (the wire
/// shape stays additive).
#[test]
fn a_client_that_states_no_version_hears_nothing_extra() {
    let dir = temp_data_dir("status-legacy");
    let lines = lines_of(&status_payload(&dir, None));
    assert!(
        !lines.iter().any(|line| line.contains("update your client")),
        "no version, no command tone: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains(" / client ")),
        "no version, no skew line: {lines:?}"
    );
}

/// The host compares the client's declared actions with its own catalog
/// and composes the advice; a full set never speaks, whatever the
/// versions are.
#[test]
fn the_host_composes_the_advice_from_the_two_catalogs() {
    let dir = temp_data_dir("status-advice");
    let all: Vec<String> = openbutler_protocol::ACTIONS
        .iter()
        .map(|action| action.name.to_owned())
        .collect();

    // Full set + an older version: no advice (the plain info line
    // already carries the versions).
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some("0.0.0"),
        Some(serde_json::json!(all.clone())),
    ));
    assert!(
        !lines.iter().any(|line| line.contains("update")),
        "a matching catalog says nothing: {lines:?}"
    );

    // One action missing + an older version: the client hears it.
    let mut behind = all.clone();
    behind.pop();
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some("0.0.0"),
        Some(serde_json::json!(behind)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "This client is out of date: update it."),
        "the host names the direction: {lines:?}"
    );

    // A newer client that still knows an action the host does not
    // declare: the host hears it.
    let mut ahead = all.clone();
    ahead.push("legacy.removed.action".to_owned());
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some("999.0.0"),
        Some(serde_json::json!(ahead)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "The host is out of date: update it."),
        "{lines:?}"
    );

    // Equal versions with a delta: neither side is newer - update both.
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        Some(env!("CARGO_PKG_VERSION")),
        Some(serde_json::json!(ahead)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "Client and host do not match: update both."),
        "{lines:?}"
    );

    // No versions: only the direction the catalogs prove.
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        None,
        Some(serde_json::json!(behind)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "This client is out of date: update it."),
        "{lines:?}"
    );

    // Versionless with a host-only extra: the removal case is ambiguous.
    let lines = lines_of(&status_payload_with_actions(
        &dir,
        None,
        Some(serde_json::json!(ahead)),
    ));
    assert!(
        lines
            .iter()
            .any(|line| line == "Client and host do not match: update both."),
        "{lines:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A malformed list is refused before any answer: the shape is the
/// client's to keep, the judgment is the host's.
#[test]
fn a_malformed_action_list_is_refused() {
    let dir = temp_data_dir("status-actions-shape");
    let host = Host::new();
    let mut state = bound_state();
    state.trust_machine_identity();
    let mut request = DaemonRequest::new("t-1", "status");
    request
        .payload
        .insert("actions".to_owned(), serde_json::json!("status"));
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Failure { error, .. } = response else {
        panic!("a malformed list must be refused, got {response:?}");
    };
    assert_eq!(error, "actions must be an array of action names.");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The composed screen: host, state, session, then the attached list —
/// each row states only facts its owner knows, and the payload carries
/// the capabilities array plus the new clients array.
#[test]
fn the_screen_lists_the_attached_clients_it_knows() {
    let dir = temp_data_dir("status-attached");
    let host = Host::new();
    // Two connections stated who they are through the roster, the way
    // admission and a restating request fill it.
    let first = quiet_sink();
    let second = quiet_sink();
    let first_id = host.clients().register(first, Door::Tcp);
    host.clients().identify(
        first_id,
        Some("user-1"),
        Some("device-a"),
        Some(("client-1", "1.0.0")),
    );
    let second_id = host.clients().register(second, Door::Pipe);
    host.clients()
        .identify(second_id, Some("user-2"), Some(""), None);

    let mut state = DispatchState::new();
    state.trust_machine_identity();
    state.set_roster_id(second_id);
    let mut request = DaemonRequest::new("t-1", "status");
    request
        .payload
        .insert("clientName".to_owned(), serde_json::json!("client-2"));
    request
        .payload
        .insert("clientVersion".to_owned(), serde_json::json!("2.0.0"));
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut state, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    let lines = lines_of(&result);

    assert!(
        lines.iter().any(|line| line == "clients:   2 attached"),
        "the header counts the attachments: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line
            .starts_with("  user-1 (device-a) \u{2014} client-1 1.0.0 \u{2014} tcp, since ")),
        "the first stated identity appears: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("  user-2 \u{2014} client-2 2.0.0 \u{2014} pipe, since ")),
        "the restated client pair appears: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains("capabilities:")),
        "no key row on the screen: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains(" / client ")),
        "no skew row on the screen: {lines:?}"
    );
    assert!(result["capabilities"].is_array(), "keys travel as JSON");

    let clients = result["clients"]
        .as_array()
        .expect("the attached array rides along");
    assert_eq!(clients.len(), 2);
    assert_eq!(clients[0]["user"], "user-1");
    assert_eq!(clients[0]["device"], "device-a");
    assert_eq!(clients[0]["client"], "client-1");
    assert_eq!(clients[0]["version"], "1.0.0");
    assert_eq!(clients[0]["door"], "tcp");
    assert!(clients[0]["since"].as_str().unwrap().ends_with('Z'));
    assert_eq!(clients[1]["user"], "user-2");
    assert_eq!(clients[1]["client"], "client-2");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The session row is connection-scoped: a remote connection names the
/// identity admission resolved, the pipe speaks for the machine.
#[test]
fn the_session_row_names_the_asking_connection() {
    let dir = temp_data_dir("status-session");
    let host = Host::new();

    // Remote with a stated user and device.
    let sink = quiet_sink();
    let id = host.clients().register(sink, Door::Tcp);
    host.clients()
        .identify(id, Some("user-1"), Some("device-a"), None);
    let mut remote = DispatchState::new();
    common::admit_as_admin(&mut remote);
    remote.set_roster_id(id);
    let request = DaemonRequest::new("t-1", "status");
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut remote, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    assert!(
        lines_of(&result)
            .iter()
            .any(|line| line == "session:   user-1 (device-a) \u{2014} via tcp"),
        "the remote session line states the resolved identity: {:?}",
        lines_of(&result)
    );

    // Remote with an empty device drops the parenthetical.
    host.clients().identify(id, Some("user-1"), Some(""), None);
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut remote, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    assert!(
        lines_of(&result)
            .iter()
            .any(|line| line == "session:   user-1 \u{2014} via tcp"),
        "an unstated device is omitted: {:?}",
        lines_of(&result)
    );

    // The pipe speaks for the machine.
    let mut pipe = bound_state();
    pipe.trust_machine_identity();
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut pipe, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    assert!(
        lines_of(&result)
            .iter()
            .any(|line| line == "session:   local admin \u{2014} via pipe"),
        "the pipe session line names the local admin: {:?}",
        lines_of(&result)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A pipe connection that signed in is its account on the status
/// screen too: the session row reads the same identity whoami does,
/// not the machine. The clients row of a sessionless pipe names the
/// local admin the same way.
#[test]
fn the_pipe_session_line_names_the_signed_in_account() {
    let dir = temp_data_dir("status-pipe-session");
    let host = Host::new();
    let mut request = DaemonRequest::new("t-1", "status");
    request
        .payload
        .insert("clientName".to_owned(), serde_json::json!("cli"));
    request
        .payload
        .insert("clientVersion".to_owned(), serde_json::json!("1.0.0"));

    // What the pipe's login admission leaves on the connection.
    let mut signed_in = bound_state();
    signed_in.trust_machine_identity();
    signed_in.set_actor("ses-PIPE000001");
    signed_in.set_user("usr-OWNER00001");
    signed_in.set_role("admin");
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut signed_in, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    assert!(
        lines_of(&result)
            .iter()
            .any(|line| line == "session:   usr-OWNER00001 \u{2014} via pipe"),
        "a signed-in pipe session row names the account: {:?}",
        lines_of(&result)
    );

    // The clients row of a sessionless pipe connection: local admin.
    let sink = quiet_sink();
    let id = host.clients().register(sink, Door::Pipe);
    host.clients().identify(id, Some(""), Some(""), None);
    let mut sessionless = bound_state();
    sessionless.trust_machine_identity();
    sessionless.set_roster_id(id);
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut sessionless, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer, got {response:?}");
    };
    assert!(
        lines_of(&result)
            .iter()
            .any(|line| line.starts_with("  local admin \u{2014} ")),
        "the sessionless pipe client row reads local admin: {:?}",
        lines_of(&result)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The count field is presence information too: a scoped caller
/// reads only its own visible connections, in the list and in the
/// `connectedClients` number alike.
#[test]
fn a_scoped_callers_connected_count_matches_its_visible_roster() {
    let dir = temp_data_dir("status-scoped-count");
    let host = Host::new();
    // Two attachments belong to the member, one to somebody else.
    for account in ["usr-MEMBER0001", "usr-MEMBER0001", "usr-OTHER00001"] {
        let id = host.clients().register(quiet_sink(), Door::Tcp);
        host.clients().identify_account(id, account);
    }
    let mut member = DispatchState::new();
    member.set_remote(true);
    member.set_user("usr-MEMBER0001");
    member.set_role("member");
    member.set_capabilities([
        "catalog.read".to_owned(),
        "notifications".to_owned(),
        "self".to_owned(),
        "sessions.read".to_owned(),
        "sessions.write".to_owned(),
        "status.read".to_owned(),
    ]);
    let request = DaemonRequest::new("t-1", "status");
    let response = openbutler_daemon::dispatch::handle(&host, &dir, &mut member, &request);
    let DaemonResponse::Success { result, .. } = response else {
        panic!("status must answer for the member, got {response:?}");
    };
    let clients = result["clients"].as_array().expect("clients array");
    assert_eq!(
        clients.len(),
        2,
        "only the member's own connections: {clients:?}"
    );
    assert_eq!(
        result["connectedClients"], 2,
        "the count field matches the visible roster, never the host total"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
