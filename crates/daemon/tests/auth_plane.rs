#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Auth plane contract: login, the device sessions it mints, and the remote
//! TCP admission gate.
//!
//! These run against scratch data directories and loopback listeners, so the
//! rules (fail-closed verification, the fixed refusals, the 10 s silent-socket
//! deadline) are pinned without touching any real install or port.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use openbutler_daemon::auth::{SessionStore, UserStore};
use openbutler_daemon::dispatch::{self, DispatchState, Host};
use openbutler_daemon::server;
use openbutler_protocol::{
    DaemonRequest, DaemonResponse, LOGIN_FAILED, LOGIN_THROTTLED, NO_ACCOUNT,
    REMOTE_FIRST_FRAME_REFUSED, SESSION_REFUSED,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("ob-auth-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    base
}

// --- Remote TCP admission gate -----------------------------------------------

type Writer = futures_util::stream::SplitSink<
    WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;
type Lines =
    futures_util::stream::SplitStream<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>>;

async fn connect(addr: std::net::SocketAddr) -> (Writer, Lines) {
    let (socket, _) = connect_async(format!("ws://{addr}/ws"))
        .await
        .expect("loopback upgrade");
    socket.split()
}

async fn send(writer: &mut Writer, value: &Value) {
    writer
        .send(Message::Text(format!("{value}\n").into()))
        .await
        .expect("frame write");
}

async fn recv(lines: &mut Lines) -> Value {
    // 30 s, not 3: a loaded CI runner (whole suite in parallel) can starve
    // a test thread long enough to outlive a tighter deadline - this very
    // deadline cost a release run a rerun once (the response arrived in
    // milliseconds on every unstarved run). Hold the line wide enough for
    // the worst runner, not for the happy path.
    let message = tokio::time::timeout(Duration::from_secs(30), lines.next())
        .await
        .expect("response must arrive")
        .expect("connection must not close before a response")
        .expect("a websocket message");
    let text = match message {
        Message::Text(text) => text.as_str().to_owned(),
        Message::Binary(bytes) => String::from_utf8(bytes.to_vec()).expect("utf-8 frame"),
        other => panic!("expected a data frame, got {other:?}"),
    };
    serde_json::from_str(&text).expect("response is one JSON frame")
}

async fn recv_eof(lines: &mut Lines) {
    let outcome = tokio::time::timeout(Duration::from_secs(30), lines.next())
        .await
        .expect("the gate must close a refused connection promptly");
    assert!(
        matches!(outcome, None | Some(Ok(Message::Close(_)))),
        "expected a close after the refusal"
    );
}

#[tokio::test]
async fn a_bad_token_gets_the_fixed_refusal_and_the_connection_closes() {
    let dir = scratch("gate-bad");
    let host = std::sync::Arc::new(Host::new());
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("bind");

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "a2", "action": "auth", "token": "obt_nope"}),
    )
    .await;
    let refused = recv(&mut lines).await;
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error"], SESSION_REFUSED);
    recv_eof(&mut lines).await;

    host.request_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_well_formed_request_as_first_frame_is_refused_and_closed() {
    let dir = scratch("gate-first");
    let host = std::sync::Arc::new(Host::new());
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("bind");

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "s9", "action": "status"}),
    )
    .await;
    let refused = recv(&mut lines).await;
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error"], REMOTE_FIRST_FRAME_REFUSED);
    assert_eq!(refused["id"], "s9", "the refusal echoes the frame id");
    recv_eof(&mut lines).await;

    host.request_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admission_resource_limits_fail_closed() {
    let dir = scratch("gate-limits");
    let host = std::sync::Arc::new(Host::new());
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("bind");

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "x".repeat(65),
            "action": "auth",
            "token": "obt_nope"
        }),
    )
    .await;
    let refused = recv(&mut lines).await;
    assert_eq!(refused["error"], REMOTE_FIRST_FRAME_REFUSED);
    assert_eq!(refused["id"], "", "an invalid id must not be echoed");
    recv_eof(&mut lines).await;

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "a1",
            "action": "auth",
            "token": "x".repeat(129)
        }),
    )
    .await;
    let refused = recv(&mut lines).await;
    assert_eq!(refused["error"], REMOTE_FIRST_FRAME_REFUSED);
    assert_eq!(refused["id"], "a1");
    recv_eof(&mut lines).await;

    let (mut write, mut lines) = connect(addr).await;
    let deep = format!("{}0{}", "[".repeat(200), "]".repeat(200));
    let frame =
        format!(r#"{{"version":2,"id":"a2","action":"auth","token":"obt_nope","unknown":{deep}}}"#);
    write
        .send(Message::Text(format!("{frame}\n").into()))
        .await
        .expect("deep frame write");
    recv_eof(&mut lines).await;

    let (mut write, mut lines) = connect(addr).await;
    let oversized = json!({
        "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
        "id": "a3",
        "action": "auth",
        "token": "obt_nope",
        "unknown": "x".repeat(openbutler_protocol::MAX_ADMISSION_FRAME_BYTES)
    });
    write
        .send(Message::Text(format!("{oversized}\n").into()))
        .await
        .expect("oversized frame write");
    recv_eof(&mut lines).await;

    host.request_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_silent_remote_socket_is_closed_after_the_auth_deadline() {
    let dir = scratch("gate-silent");
    let host = std::sync::Arc::new(Host::new());
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_millis(120),
    )
    .await
    .expect("bind");

    let (_write, mut lines) = connect(addr).await;
    recv_eof(&mut lines).await;

    host.request_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
// --- Account sign-in ---------------------------------------------------------

/// A routine session presentation is not evidence. The chain grows on the
/// credential sign-in (and on denials) - never on every connection a stored
/// session opens, or one command per run would bury the chain in rows.
#[tokio::test]
async fn presenting_a_stored_session_adds_no_audit_row() {
    let dir = scratch("audit-presentation");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("bind");

    // The credential sign-in is the evidence.
    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "l1",
            "action": "login",
            "username": "owner",
            "password": "correct horse battery",
            "device": "test-laptop"
        }),
    )
    .await;
    let issued = recv(&mut lines).await;
    assert_eq!(issued["ok"], true, "sign-in succeeds");
    let token = issued["result"]["token"]
        .as_str()
        .expect("login carries the session token")
        .to_owned();
    drop(write);
    assert_eq!(
        audit_rows(&dir),
        1,
        "the credential login is exactly one row"
    );
    // The row carries the account behind the session, not just the device.
    let account_id = UserStore::new(&dir)
        .verify("owner", "correct horse battery")
        .expect("verify runs")
        .expect("the account exists");
    let row: Value = std::fs::read_to_string(dir.join("audit").join("audit.jsonl"))
        .expect("the chain")
        .lines()
        .next()
        .map(|line| serde_json::from_str(line).expect("the record parses"))
        .expect("one row");
    assert_eq!(
        row["user"].as_str(),
        Some(account_id.as_str()),
        "the sign-in evidence names the account"
    );
    assert!(
        row["actor"]
            .as_str()
            .is_some_and(|actor| actor != account_id),
        "actor stays the device session; user is the account"
    );

    // Two fresh connections presenting the stored session add nothing.
    for round in ["a1", "a2"] {
        let (mut write, mut lines) = connect(addr).await;
        send(
            &mut write,
            &json!({
                "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
                "id": round,
                "action": "auth",
                "token": token
            }),
        )
        .await;
        let admitted: Value = recv(&mut lines).await;
        assert_eq!(admitted["result"]["authenticated"], true);
        drop(write);
    }
    assert_eq!(
        audit_rows(&dir),
        1,
        "a stored-session presentation is a cookie, not evidence"
    );

    host.request_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Counts the audit rows on disk; an absent chain counts as zero.
fn audit_rows(dir: &std::path::Path) -> usize {
    let path = dir.join("audit").join("audit.jsonl");
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0)
}

#[tokio::test]
async fn a_login_mints_a_session_and_the_session_admits_later_connections() {
    let dir = scratch("login-ok");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws("127.0.0.1:0", host, dir.clone(), Duration::from_secs(5))
        .await
        .expect("bind");

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "l1",
            "action": "login",
            "username": "owner",
            "password": "correct horse battery",
            "device": "test-laptop"
        }),
    )
    .await;
    let issued = recv(&mut lines).await;
    assert_eq!(issued["ok"], true, "sign-in succeeds");
    let token = issued["result"]["token"]
        .as_str()
        .expect("login carries the session token")
        .to_owned();
    assert!(
        token.starts_with("obt_"),
        "the session token keeps its prefix"
    );
    let device_id = issued["result"]["deviceId"]
        .as_str()
        .expect("login names the session it minted")
        .to_owned();
    assert!(!device_id.is_empty());
    assert!(
        issued["result"]["expiresAt"]
            .as_str()
            .is_some_and(|stamp| stamp.ends_with('Z')),
        "the expiry is an ISO stamp"
    );
    drop(write);

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "a1", "action": "auth", "token": token}),
    )
    .await;
    let admitted: Value = recv(&mut lines).await;
    assert_eq!(
        admitted["result"]["authenticated"], true,
        "the minted session admits the next connection"
    );
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "s1", "action": "status"}),
    )
    .await;
    assert_eq!(
        recv(&mut lines).await["ok"],
        true,
        "dispatch runs after sign-in"
    );

    SessionStore::new(&dir)
        .revoke(&device_id, chrono::Utc::now().timestamp_millis() as u64)
        .expect("revoke the live session");
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "s2", "action": "status"}),
    )
    .await;
    recv_eof(&mut lines).await;

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_host_without_an_account_refuses_to_open_the_door() {
    let dir = scratch("login-no-account");
    let host = std::sync::Arc::new(Host::new());
    let outcome =
        server::http::serve_ws("127.0.0.1:0", host, dir.clone(), Duration::from_secs(5)).await;
    match outcome {
        Err(server::socket::ListenError::NoAccount) => {}
        other => panic!("a host with no account must not bind, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unknown_username_answers_like_a_wrong_password() {
    let dir = scratch("login-unknown-user");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws("127.0.0.1:0", host, dir.clone(), Duration::from_secs(5))
        .await
        .expect("bind");

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "u1",
            "action": "login",
            "username": "someone-else",
            "password": "correct horse battery"
        }),
    )
    .await;
    assert_eq!(
        recv(&mut lines).await["error"],
        LOGIN_FAILED,
        "the answer never says which half was wrong"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn five_wrong_passwords_shut_the_door_and_the_right_one_does_not_open_it() {
    let dir = scratch("login-lock");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws("127.0.0.1:0", host, dir.clone(), Duration::from_secs(5))
        .await
        .expect("bind");

    for attempt in 1..=5 {
        let (mut write, mut lines) = connect(addr).await;
        send(
            &mut write,
            &json!({
                "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
                "id": format!("w{attempt}"),
                "action": "login",
                "username": "owner",
                "password": "wrong"
            }),
        )
        .await;
        assert_eq!(
            recv(&mut lines).await["error"],
            LOGIN_FAILED,
            "attempt {attempt} answers the fixed refusal"
        );
    }

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "w6",
            "action": "login",
            "username": "owner",
            "password": "correct horse battery"
        }),
    )
    .await;
    assert_eq!(
        recv(&mut lines).await["error"],
        LOGIN_THROTTLED,
        "the lock holds even for the right password"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_deleted_account_turns_a_login_into_the_fixed_no_account_answer() {
    let dir = scratch("login-deleted");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws("127.0.0.1:0", host, dir.clone(), Duration::from_secs(5))
        .await
        .expect("bind");
    // The account lives in the database now; losing that store between bind
    // and sign-in is the same honest "no account" answer as deleting the
    // legacy file was.
    for name in ["openbutler.db", "openbutler.db-wal", "openbutler.db-shm"] {
        let path = dir.join(name);
        if path.exists() {
            std::fs::remove_file(&path).expect("remove the account store");
        }
    }

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "d1",
            "action": "login",
            "username": "owner",
            "password": "correct horse battery"
        }),
    )
    .await;
    assert_eq!(
        recv(&mut lines).await["error"],
        NO_ACCOUNT,
        "an account that vanished between bind and sign-in answers honestly"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_emit_pushes_the_frame_to_every_other_connection() {
    let dir = scratch("notif-push");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("bind");

    // One credential sign-in mints the token both connections present.
    let (mut login_write, mut login_lines) = connect(addr).await;
    send(
        &mut login_write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "n0",
            "action": "login",
            "username": "owner",
            "password": "correct horse battery",
            "device": "test-laptop"
        }),
    )
    .await;
    let issued = recv(&mut login_lines).await;
    assert_eq!(issued["ok"], true, "sign-in succeeds");
    let token = issued["result"]["token"]
        .as_str()
        .expect("login carries the session token")
        .to_owned();
    // B stays on this very connection — the login it just completed
    // admitted it, so its sink sits on the roster for the whole test and
    // the delivered count below stays deterministic.
    let lines_b = &mut login_lines;

    // …A produces the notification.
    let (mut write_a, mut lines_a) = connect(addr).await;
    send(
        &mut write_a,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "n2",
            "action": "auth",
            "token": token
        }),
    )
    .await;
    assert_eq!(recv(&mut lines_a).await["result"]["authenticated"], true);
    send(
        &mut write_a,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "n3",
            "action": "notifications.emit",
            "kind": "update.available",
            "level": "info",
            "title": "A new release exists",
            "body": "v0.0.12 is out."
        }),
    )
    .await;
    let accepted = recv(&mut lines_a).await;
    assert_eq!(accepted["ok"], true, "the emit is accepted: {accepted}");
    assert_eq!(
        accepted["result"]["delivered"], 1,
        "B's sink took the frame; A's own was skipped"
    );

    // B hears the live frame without asking for it.
    let frame = recv(lines_b).await;
    assert_eq!(frame["event"], "notification");
    assert_eq!(frame["title"], "A new release exists");
    assert_eq!(frame["message"], "v0.0.12 is out.");

    host.request_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_sign_out_revokes_the_session_and_the_token_stops_admitting() {
    let dir = scratch("logout");
    UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let host = std::sync::Arc::new(Host::new());
    let addr = server::http::serve_ws("127.0.0.1:0", host, dir.clone(), Duration::from_secs(5))
        .await
        .expect("bind");

    // Sign in once and keep the token.
    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({
            "version": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "id": "l1",
            "action": "login",
            "username": "owner",
            "password": "correct horse battery",
            "device": "test-laptop"
        }),
    )
    .await;
    let issued = recv(&mut lines).await;
    assert_eq!(issued["ok"], true, "sign-in succeeds");
    let token = issued["result"]["token"]
        .as_str()
        .expect("login carries the session token")
        .to_owned();
    drop(write);

    // Authenticate a fresh connection and sign out over it.
    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "a1", "action": "auth", "token": token}),
    )
    .await;
    assert_eq!(
        recv(&mut lines).await["result"]["authenticated"],
        true,
        "the session admits before the sign-out"
    );
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "o1", "action": "auth.logout"}),
    )
    .await;
    let signed_out = recv(&mut lines).await;
    assert_eq!(signed_out["ok"], true, "the sign-out is accepted");
    assert_eq!(
        signed_out["result"]["revoked"], true,
        "the session row is revoked"
    );
    drop(write);

    // The same token no longer admits anyone.
    let (mut write2, mut lines2) = connect(addr).await;
    send(
        &mut write2,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "a2", "action": "auth", "token": token}),
    )
    .await;
    let refused = recv(&mut lines2).await;
    assert_eq!(refused["ok"], false, "the revoked token is refused");
    assert_eq!(
        refused["error"], SESSION_REFUSED,
        "the fixed sign-in sentence is what a revoked session hears"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_sign_out_without_a_session_says_so_instead_of_pretending() {
    let dir = scratch("logout-none");
    let host = Host::new();
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let response = dispatch::handle(
        &host,
        &dir,
        &mut state,
        &DaemonRequest::new("t1", "auth.logout"),
    );
    match response {
        DaemonResponse::Failure { error, .. } => assert!(
            error.contains("no session to sign out"),
            "the pipe has no session to revoke: {error}"
        ),
        other => panic!("a session-less sign-out must be refused: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_uninstall_ask_points_at_the_control_plane() {
    let dir = scratch("stale-uninstall");
    let host = Host::new();
    let mut state = DispatchState::new();
    state.trust_machine_identity();
    let response = dispatch::handle(
        &host,
        &dir,
        &mut state,
        &DaemonRequest::new("t1", "daemon.disable"),
    );
    match response {
        DaemonResponse::Failure { error, .. } => assert!(
            error.contains("control plane") && error.contains("openbutler daemon uninstall"),
            "the door points at the plane, never at an unknown action: {error}"
        ),
        other => panic!("a stale ask is refused with the pointer: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (security hunt): a revoked session's idle framed
/// connection must end within one session lease (30 s, the same
/// cadence the executor pump uses) instead of living forever —
/// before the lease, a revoked connection kept receiving live
/// pushes (notifications, fan-out) because revalidation only ran
/// when the connection next spoke. This test pays the lease wait
/// once; the deadline is the lease plus slack for a loaded runner.
#[tokio::test]
async fn a_revoked_idle_connection_ends_within_one_lease() {
    let dir = scratch("revoked-lease");
    let host = std::sync::Arc::new(Host::new());
    let account = UserStore::new(&dir)
        .create("owner", "correct horse battery")
        .expect("account");
    let sessions = SessionStore::new(&dir);
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let issued = sessions
        .mint(&account.id, "thief-device", now)
        .expect("mint");
    let addr = server::http::serve_ws(
        "127.0.0.1:0",
        host.clone(),
        dir.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("bind");

    let (mut write, mut lines) = connect(addr).await;
    send(
        &mut write,
        &json!({"version": openbutler_protocol::DAEMON_PROTOCOL_VERSION, "id": "a1", "action": "auth", "token": issued.token}),
    )
    .await;
    let ack = recv(&mut lines).await;
    assert_eq!(ack["ok"], true, "admitted: {ack}");

    // Revoke out from under the idle connection; it sends nothing more.
    sessions.revoke(&issued.id, now).expect("revoke");

    // Within one lease the door closes it: EOF or a close frame, and
    // categorically before the 45 s bound below.
    let outcome = tokio::time::timeout(Duration::from_secs(45), lines.next()).await;
    assert!(
        matches!(outcome, Ok(None) | Ok(Some(Ok(Message::Close(_))))),
        "the revoked connection ends within one lease: {outcome:?}"
    );

    host.request_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
