#![allow(clippy::unwrap_used, clippy::expect_used)]
//! IPC server contract tests: endpoint derivation, framing, dispatch.
//!
//! Fail-before: every test runs its own server on a scratch endpoint (never
//! the machine's real pipe) and speaks the wire protocol as a client would.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{pretty_session, session_id, temp_data_dir, write_session};
use openbutler_daemon::dispatch::Host;
use openbutler_daemon::server;
use openbutler_protocol::{DAEMON_PROTOCOL_VERSION, DaemonResponse, validate_response};
use serde_json::Value;

// --- Endpoint derivation ----------------------------------------------------

#[cfg(windows)]
#[test]
fn endpoint_matches_the_pipe_name_formula() {
    use sha2::{Digest, Sha256};

    // `daemon.ts getDaemonEndpoint`: sha256 of the lowercased resolved data
    // directory, first 24 hex chars, `\\.\pipe\openbutler-<suffix>`.
    let data_dir = r"C:\ob-endpoint-fixture";
    let mut hasher = Sha256::new();
    hasher.update(data_dir.to_lowercase().to_ascii_lowercase().as_bytes());
    let digest = hasher.finalize();
    let suffix: String = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();

    let endpoint = server::socket::endpoint_for(Path::new(data_dir));
    let server::socket::Endpoint::NamedPipe(name) = endpoint.target() else {
        panic!("expected a named pipe endpoint on Windows");
    };
    assert_eq!(*name, format!(r"\\.\pipe\openbutler-{suffix}"));
}

#[cfg(unix)]
#[test]
fn endpoint_is_the_daemon_socket_inside_the_data_dir() {
    let endpoint = server::socket::endpoint_for(Path::new("/tmp/ob-endpoint-fixture"));
    let server::socket::Endpoint::UnixSocket(path) = endpoint.target() else {
        panic!("expected a unix socket endpoint");
    };
    assert_eq!(
        path,
        &std::path::PathBuf::from("/tmp/ob-endpoint-fixture/daemon.sock")
    );
}

// --- Helpers ----------------------------------------------------------------

/// A test client: named pipe on Windows, unix socket elsewhere.
#[cfg(windows)]
mod client {
    pub type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

    pub async fn connect(endpoint: &openbutler_daemon::server::socket::ResolvedEndpoint) -> Stream {
        loop {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint.socket_name())
            {
                Ok(client) => return client,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
    }
}

#[cfg(unix)]
mod client {
    pub type Stream = tokio::net::UnixStream;

    pub async fn connect(endpoint: &openbutler_daemon::server::socket::ResolvedEndpoint) -> Stream {
        loop {
            match Stream::connect(endpoint.socket_name()).await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
    }
}

async fn request(client: &mut client::Stream, frame: &str) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Frames are JSON + newline on the wire.
    let mut payload = frame.as_bytes().to_vec();
    payload.push(b'\n');
    client.write_all(&payload).await.unwrap();
    let mut buffer = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let read = client.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before a response arrived");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            let line = String::from_utf8(buffer[..newline].to_vec()).unwrap();
            return serde_json::from_str(&line).expect("response frame must be JSON");
        }
    }
}

// --- Status -----------------------------------------------------------------

#[tokio::test]
async fn status_reports_this_process_over_the_wire() {
    let data_dir = temp_data_dir("ipc-status");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    let response: Value = request(
        &mut client,
        r#"{"version":2,"id":"t-status","action":"status"}"#,
    )
    .await;

    let typed: DaemonResponse = serde_json::from_value(response).unwrap();
    validate_response(&typed, DAEMON_PROTOCOL_VERSION).expect("envelope must validate");
    let DaemonResponse::Success { result, .. } = typed else {
        panic!("status must succeed");
    };
    let status: openbutler_protocol::DaemonStatus = serde_json::from_value(result).unwrap();
    assert_eq!(status.pid, std::process::id());
    // The build line names the daemon that answered and its version: the
    // client's own version is its own, so this string is informational and is
    // never compared against the client's. The name comes from the running
    // executable, which under a test harness is the test binary.
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        status.build_id,
        Some(Some(version.to_owned())),
        "the host reports its own build identity"
    );
    let expected = format!("{} {version}", openbutler_daemon::dispatch::program_name());
    assert!(
        status
            .lines
            .iter()
            .any(|line| line.text.starts_with("host:") && line.text.contains(&expected)),
        "the screen names the running program: {:?}",
        status.lines
    );
    assert!(status.started_at.ends_with('Z'));

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

// --- Local admission --------------------------------------------------------

/// The pipe signs in: a `login` opening frame is the same admission the
/// remote socket and the control plane run - the account is verified, a
/// session is minted, and the connection then speaks for that account
/// (the roster's `session` row, `auth.logout` on the same door). Before
/// this, the pipe routed `login` to dispatch, where the catalog refused
/// it with "Unknown IPC action: login".
#[tokio::test]
async fn the_pipe_admits_a_login_opening_frame() {
    let data_dir = temp_data_dir("ipc-local-login");
    openbutler_daemon::auth::UserStore::new(&data_dir)
        .create("owner", "correct horse battery")
        .expect("the bootstrap admin row");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    let response: Value = request(
        &mut client,
        &format!(
            r#"{{"version":{},"id":"t-login","action":"login","username":"owner","password":"correct horse battery","device":"local"}}"#,
            DAEMON_PROTOCOL_VERSION
        ),
    )
    .await;
    let typed: DaemonResponse = serde_json::from_value(response).unwrap();
    validate_response(&typed, DAEMON_PROTOCOL_VERSION).expect("envelope must validate");
    let DaemonResponse::Success { result, .. } = typed else {
        panic!("the pipe must admit the sign-in");
    };
    assert!(
        result.get("deviceId").is_some_and(Value::is_string),
        "a session is issued: {result}"
    );
    assert!(
        result.get("token").is_some_and(Value::is_string),
        "the session token travels back: {result}"
    );
    assert!(
        result.get("expiresAt").is_some_and(Value::is_string),
        "the expiry travels back: {result}"
    );

    // The connection continues after admission: the next frame dispatches.
    let after: Value = request(
        &mut client,
        r#"{"version":2,"id":"t-after","action":"status"}"#,
    )
    .await;
    assert_eq!(
        after["ok"],
        Value::Bool(true),
        "status after login: {after}"
    );

    // The session the pipe minted is this connection's own: signing out
    // revokes it, the same sentence the remote door answers with.
    let out: Value = request(
        &mut client,
        r#"{"version":2,"id":"t-out","action":"auth.logout"}"#,
    )
    .await;
    assert_eq!(out["ok"], Value::Bool(true), "sign-out: {out}");
    assert_eq!(out["result"]["revoked"], Value::Bool(true), "{out}");
    assert_eq!(
        out["result"]["lines"][0]["text"], "Signed out; this device's session is revoked.",
        "the host's own sentence"
    );

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// A second sign-in from the same device REPLACES the live session:
/// the password just proved ownership, so a client that lost its
/// credential recovers instead of deadlocking against a session it
/// cannot present. The old token dies with the replacement, one
/// session per device stays, and other devices are untouched. (The
/// "already signed in" UX lives client-side, where the credential
/// actually is.)
#[tokio::test]
async fn a_repeat_sign_in_on_the_same_device_replaces_the_session() {
    let data_dir = temp_data_dir("ipc-repeat-login");
    openbutler_daemon::auth::UserStore::new(&data_dir)
        .create("owner", "correct horse battery")
        .expect("the bootstrap admin row");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let login = |device: &'static str| {
        let endpoint = endpoint.clone();
        async move {
            let mut client = client::connect(&endpoint).await;
            let response: Value = request(
                &mut client,
                &format!(
                    r#"{{"version":{},"id":"t-login","action":"login","username":"owner","password":"correct horse battery","device":"{}"}}"#,
                    DAEMON_PROTOCOL_VERSION, device
                ),
            )
            .await;
            serde_json::from_value::<DaemonResponse>(response).unwrap()
        }
    };

    // The first sign-in on this device succeeds.
    let first = login("local").await;
    let DaemonResponse::Success { result, .. } = first else {
        panic!("the first sign-in must succeed, got: {first:?}");
    };
    let token = result["token"].as_str().expect("the token").to_owned();

    // The same device again: the sign-in succeeds and REPLACES the
    // session - no orphan can lock the device out.
    let again = login("local").await;
    let DaemonResponse::Success { result, .. } = again else {
        panic!("a repeat sign-in replaces, got: {again:?}");
    };
    let replaced = result["token"].as_str().expect("the token").to_owned();
    assert_ne!(replaced, token, "a fresh session replaces the old one");

    // The replaced token no longer authenticates anything.
    let mut dead = client::connect(&endpoint).await;
    let dead_auth: Value = request(
        &mut dead,
        &format!(
            r#"{{"version":{},"id":"t-dead","action":"auth","token":"{}"}}"#,
            DAEMON_PROTOCOL_VERSION, token
        ),
    )
    .await;
    assert_eq!(
        dead_auth["ok"],
        Value::Bool(false),
        "the replaced token dies: {dead_auth}"
    );

    // The replacement authenticates.
    let mut alive = client::connect(&endpoint).await;
    let alive_auth: Value = request(
        &mut alive,
        &format!(
            r#"{{"version":{},"id":"t-alive","action":"auth","token":"{}"}}"#,
            DAEMON_PROTOCOL_VERSION, replaced
        ),
    )
    .await;
    assert_eq!(
        alive_auth["ok"],
        Value::Bool(true),
        "the replacement works: {alive_auth}"
    );

    // A different device signs in: multi-device is untouched.
    let other = login("laptop").await;
    assert!(matches!(other, DaemonResponse::Success { .. }), "{other:?}");

    // Signing out through the session itself frees the device for the
    // next sign-in.
    let mut signed = client::connect(&endpoint).await;
    let authed: Value = request(
        &mut signed,
        &format!(
            r#"{{"version":{},"id":"t-auth","action":"auth","token":"{}"}}"#,
            DAEMON_PROTOCOL_VERSION, replaced
        ),
    )
    .await;
    assert_eq!(authed["ok"], Value::Bool(true), "auth: {authed}");
    let logout: Value = request(
        &mut signed,
        r#"{"version":2,"id":"t-out","action":"auth.logout"}"#,
    )
    .await;
    assert_eq!(logout["ok"], Value::Bool(true), "logout: {logout}");
    let after = login("local").await;
    assert!(matches!(after, DaemonResponse::Success { .. }), "{after:?}");

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// The stored-session loop on the pipe: a sign-in on one connection
/// mints the token, and the next connection presents it as its
/// opening frame - admitted the same way the remote door admits it,
/// so the account rides every later request. Before this, only
/// `login` classified as admission and a stored session reached
/// dispatch as an unknown action.
#[tokio::test]
async fn the_pipe_admits_a_stored_session_on_the_next_connection() {
    let data_dir = temp_data_dir("ipc-local-auth");
    openbutler_daemon::auth::UserStore::new(&data_dir)
        .create("owner", "correct horse battery")
        .expect("the bootstrap admin row");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    // Connection one signs in and hands the token back.
    let mut first = client::connect(&endpoint).await;
    let signed_in: Value = request(
        &mut first,
        &format!(
            r#"{{"version":{},"id":"t-login","action":"login","username":"owner","password":"correct horse battery","device":"laptop"}}"#,
            DAEMON_PROTOCOL_VERSION
        ),
    )
    .await;
    let token = signed_in["result"]["token"]
        .as_str()
        .expect("the session token")
        .to_owned();

    // Connection two opens with the stored session instead.
    let mut second = client::connect(&endpoint).await;
    let admitted: Value = request(
        &mut second,
        &format!(
            r#"{{"version":{},"id":"t-auth","action":"auth","token":"{token}"}}"#,
            DAEMON_PROTOCOL_VERSION
        ),
    )
    .await;
    assert_eq!(admitted["ok"], Value::Bool(true), "admitted: {admitted}");
    assert_eq!(
        admitted["result"]["authenticated"],
        Value::Bool(true),
        "{admitted}"
    );

    // And whoami on that connection hears the account, not the machine.
    let who: Value = request(
        &mut second,
        r#"{"version":2,"id":"t-who","action":"whoami"}"#,
    )
    .await;
    assert_eq!(who["ok"], Value::Bool(true), "{who}");
    assert_eq!(who["result"]["door"], "pipe", "{who}");
    // The roster carries the sign-in the way the remote door reports
    // it: username and device on the line, role behind it.
    assert_eq!(
        who["result"]["line"], "owner (laptop) — admin — via pipe",
        "{who}"
    );
    assert_eq!(who["result"]["user"], "owner", "{who}");
    assert_eq!(who["result"]["role"], "admin", "{who}");

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

/// A wrong password on the pipe answers with the same fixed sentence
/// every other door uses - never a store detail, never "Unknown IPC
/// action".
#[tokio::test]
async fn the_pipe_refuses_a_bad_password_with_the_fixed_sentence() {
    let data_dir = temp_data_dir("ipc-local-login-bad");
    openbutler_daemon::auth::UserStore::new(&data_dir)
        .create("owner", "correct horse battery")
        .expect("the bootstrap admin row");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    let response: Value = request(
        &mut client,
        &format!(
            r#"{{"version":{},"id":"t-bad","action":"login","username":"owner","password":"wrong password","device":"local"}}"#,
            DAEMON_PROTOCOL_VERSION
        ),
    )
    .await;
    let typed: DaemonResponse = serde_json::from_value(response).unwrap();
    let DaemonResponse::Failure { error, .. } = typed else {
        panic!("a wrong password must be refused");
    };
    assert_eq!(error, openbutler_protocol::auth::LOGIN_FAILED);

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

// --- Endpoint exclusivity ---------------------------------------------------

/// The first pipe instance claims the name exclusively: a held name must
/// fail the server closed instead of splitting clients with a squatter.
#[cfg(windows)]
#[tokio::test]
async fn a_held_pipe_name_fails_the_server_closed() {
    let data_dir = temp_data_dir("ipc-squat");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let _squatter = tokio::net::windows::named_pipe::ServerOptions::new()
        .create(endpoint.socket_name())
        .expect("the squatter holds the name");

    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        served.is_finished(),
        "the server must refuse to run beside a held name"
    );
    let outcome = served.await.expect("the task answers");
    assert!(outcome.is_err(), "the refusal is an error, not a split");
    assert!(!host.is_ready(), "a held name never reads as ready");

    let _ = std::fs::remove_dir_all(&data_dir);
}

// --- session.list ------------------------------------------------------------

#[tokio::test]
async fn session_list_returns_summaries_from_disk() {
    let data_dir = temp_data_dir("ipc-list");
    let id = session_id(21);
    write_session(
        &data_dir,
        &id,
        &pretty_session(&id, None, "Wire chat", true),
    );

    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    // The session surface needs a signed-in connection.
    openbutler_daemon::auth::UserStore::new(&data_dir)
        .create("owner", "correct horse battery")
        .expect("the bootstrap admin row");
    let login: Value = request(
        &mut client,
        &format!(
            r#"{{"version":{},"id":"t-login","action":"login","username":"owner","password":"correct horse battery","device":"local"}}"#,
            DAEMON_PROTOCOL_VERSION
        ),
    )
    .await;
    assert_eq!(login["ok"], Value::Bool(true), "login: {login}");

    let response: Value = request(
        &mut client,
        r#"{"version":2,"id":"t-list","action":"session.list"}"#,
    )
    .await;

    let typed: DaemonResponse = serde_json::from_value(response).unwrap();
    validate_response(&typed, DAEMON_PROTOCOL_VERSION).expect("envelope must validate");
    let DaemonResponse::Success { result, .. } = typed else {
        panic!("session.list must succeed");
    };
    let sessions = result["sessions"]
        .as_array()
        .expect("result carries the summary rows");
    assert_eq!(sessions.len(), 1);
    // The host composes the picker screen alongside the rows.
    assert_eq!(result["lines"].as_array().expect("a screen").len(), 1);
    assert!(result["lines"][0]["text"].as_str().unwrap().contains(&id));
    assert_eq!(sessions[0]["id"], id);
    assert_eq!(sessions[0]["title"], "Wire chat");

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

// --- Failure paths -----------------------------------------------------------

/// This test's frame I/O with a buffer that survives across frames: the
/// attach answer and its snapshot event can coalesce into one read, and
/// a per-call buffer would drop the event line (the shared `request`
/// helper discards everything after the first newline).
async fn read_frame(client: &mut client::Stream, buffer: &mut Vec<u8>) -> Value {
    use tokio::io::AsyncReadExt;
    loop {
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=newline).collect();
            return serde_json::from_slice(&line[..line.len() - 1]).expect("frame must be JSON");
        }
        let mut chunk = [0u8; 4096];
        let read = client.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before a response arrived");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

async fn send_frame(client: &mut client::Stream, buffer: &mut Vec<u8>, frame: Value) -> Value {
    use tokio::io::AsyncWriteExt;
    let mut payload = frame.to_string().into_bytes();
    payload.push(b'\n');
    client.write_all(&payload).await.unwrap();
    read_frame(client, buffer).await
}

#[tokio::test]
async fn unknown_action_is_a_failure_response() {
    let data_dir = temp_data_dir("ipc-unknown");
    // A bound connection is required for an unknown action to even reach
    // the switch: an unattached frame is refused by the bindingKey
    // gate first (daemon-host.ts L3478 precedes the L359 default arm).
    let chat = session_id(7);
    write_session(
        &data_dir,
        &chat,
        &pretty_session(&chat, Some(r"C:\ws\wire"), "Wire", true),
    );
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    let mut buffer: Vec<u8> = Vec::new();

    // The session surface (attach below) needs a signed-in connection.
    openbutler_daemon::auth::UserStore::new(&data_dir)
        .create("owner", "correct horse battery")
        .expect("the bootstrap admin row");
    let login: Value = request(
        &mut client,
        &format!(
            r#"{{"version":{},"id":"t-login","action":"login","username":"owner","password":"correct horse battery","device":"local"}}"#,
            DAEMON_PROTOCOL_VERSION
        ),
    )
    .await;
    assert_eq!(login["ok"], Value::Bool(true), "login: {login}");

    // Unattached: the catalog answers first. A name it does not declare is
    // not an action, so the refusal is about the name and not about the
    // missing binding the old order reported.
    let gate = send_frame(
        &mut client,
        &mut buffer,
        serde_json::json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "t-gate", "action": "does.not.exist"}),
    )
    .await;
    let gate: DaemonResponse = serde_json::from_value(gate).unwrap();
    let DaemonResponse::Failure { error, ok, .. } = gate else {
        panic!("an unattached unknown action must fail");
    };
    assert!(!ok);
    assert_eq!(error, "Unknown IPC action: does.not.exist");

    // Bind the connection the way any client does.
    let attach = send_frame(
        &mut client,
        &mut buffer,
        serde_json::json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "t-attach",
            "action": "attach",
            "clientKind": "terminal",
            "chatSessionId": chat,
        }),
    )
    .await;
    let attach: DaemonResponse = serde_json::from_value(attach).unwrap();
    let DaemonResponse::Success { result, .. } = attach else {
        panic!("attach must succeed");
    };
    let key = result["bindingKey"]
        .as_str()
        .expect("the attach answers a bindingKey")
        .to_owned();
    // The snapshot event rides behind the response (L1459): read it as
    // its own frame so the next read is the next response.
    let event = read_frame(&mut client, &mut buffer).await;
    assert_eq!(
        event.get("event").and_then(Value::as_str),
        Some("snapshot"),
        "the attach queues a snapshot event behind its answer"
    );

    // Attached: the unknown action reaches the switch and answers with
    // its own name.
    let response = send_frame(
        &mut client,
        &mut buffer,
        serde_json::json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "t-unknown",
            "action": "does.not.exist",
            "bindingKey": key,
        }),
    )
    .await;

    let typed: DaemonResponse = serde_json::from_value(response).unwrap();
    validate_response(&typed, DAEMON_PROTOCOL_VERSION).expect("envelope must validate");
    let DaemonResponse::Failure { error, ok, .. } = typed else {
        panic!("unknown actions must fail");
    };
    assert!(!ok);
    assert_eq!(error, "Unknown IPC action: does.not.exist");

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn unsupported_version_is_rejected_with_the_current_version_echoed() {
    let data_dir = temp_data_dir("ipc-version");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    let response: Value = request(
        &mut client,
        r#"{"version":1,"id":"t-v1","action":"status"}"#,
    )
    .await;

    assert_eq!(response["version"], DAEMON_PROTOCOL_VERSION);
    assert_eq!(response["ok"], false);
    assert!(
        response["error"]
            .as_str()
            .expect("error text")
            .contains("protocol version")
    );

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn malformed_frame_closes_the_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let data_dir = temp_data_dir("ipc-malformed");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    client.write_all(b"{not json\n").await.unwrap();
    let mut buffer = [0u8; 64];
    let read = client.read(&mut buffer).await.unwrap();
    assert_eq!(read, 0, "the server must close a malformed connection");

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

// --- Lifecycle ---------------------------------------------------------------

#[tokio::test]
async fn stop_action_shuts_the_server_down() {
    let data_dir = temp_data_dir("ipc-stop");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    let mut client = client::connect(&endpoint).await;
    let response: Value = request(
        &mut client,
        r#"{"version":2,"id":"t-stop","action":"stop"}"#,
    )
    .await;
    assert_eq!(response["ok"], true);

    tokio::time::timeout(Duration::from_secs(5), served)
        .await
        .expect("serve must return after stop")
        .expect("serve task must not panic")
        .expect("serve must exit cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn stop_with_restart_notifies_the_other_connections_over_the_wire() {
    let data_dir = temp_data_dir("ipc-restart-notify");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    // A round-trip proves the connection is fully served (and therefore on
    // the roster) before the stop fires.
    let mut other = client::connect(&endpoint).await;
    let mut other_buffer = Vec::new();
    let hello = send_frame(
        &mut other,
        &mut other_buffer,
        serde_json::json!({ "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "t-hello", "action": "status" }),
    )
    .await;
    assert_eq!(hello["ok"], true);

    let mut requester = client::connect(&endpoint).await;
    let mut requester_buffer = Vec::new();
    // A plain stop over the wire: the restart flag is exercised through
    // the direct dispatch pin (stop_restart), while this pin owns the
    // transport - a server that builds its own connection state can
    // never install the restart seam, and the arm refuses to relaunch a
    // program that is not openbutlerd (a test binary here).
    let response = send_frame(
        &mut requester,
        &mut requester_buffer,
        serde_json::json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "t-stop",
            "action": "stop",
        }),
    )
    .await;
    assert_eq!(response["ok"], true);
    assert_eq!(response["result"]["stopping"], true);

    let event = read_frame(&mut other, &mut other_buffer).await;
    assert_eq!(event["event"], "notification");
    assert_eq!(event["title"], "OpenButler host stopping");
    assert_eq!(event["message"], "The owner requested a shutdown.");

    // The requester hears the stop through its response, never as a
    // notification: its next frame is a close, an error, or silence.
    assert!(
        !requester_buffer.contains(&b'\n'),
        "the response carried no notification behind it: {:?}",
        String::from_utf8_lossy(&requester_buffer)
    );
    {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 1024];
        match tokio::time::timeout(Duration::from_millis(300), requester.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {}
            Ok(Ok(read)) => panic!(
                "the requester must not receive a notification frame: {}",
                String::from_utf8_lossy(&chunk[..read])
            ),
        }
    }

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}
