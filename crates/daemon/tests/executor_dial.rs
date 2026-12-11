//! The executor's dial and handshake against scripted fake daemons
//! (faz8b task2): the credential fails before any byte leaves, the
//! auth frame carries the stored token, the subscribe carries this
//! machine's origin id, and the daemon's refusal propagates verbatim.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::Duration;

use common::{
    TestDoor, bind_pipe, handshake, hello, parse, response, temp_data_dir, wait_connected,
    write_credential,
};
use openbutler_daemon::config;
use openbutler_daemon::executor::dial_and_subscribe;

/// The refusal copy for a machine that never signed in (faz8b task2,
/// verbatim in the plan).
const NO_SIGN_IN: &str = "The executor has no sign-in on this machine. Run openbutler login first.";

// --- the missing credential ------------------------------------------------

#[tokio::test]
async fn a_missing_credential_fails_before_any_frame() {
    let dir = temp_data_dir("dial-no-credential");
    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;
    // If the dialer touched the door, this accept would complete...
    let accepted = tokio::spawn(async move { wait_connected(listener).await });
    let error = dial_and_subscribe(&dir)
        .await
        .expect_err("no credential means no dial");
    assert_eq!(error, NO_SIGN_IN, "the fixed sentence");

    // ...and it never does: the accept times out with the dialer already
    // refused — not a single byte reached the door.
    let raced = tokio::time::timeout(Duration::from_millis(300), accepted).await;
    assert!(raced.is_err(), "the door never saw a connection");

    let _ = std::fs::remove_dir_all(&dir);
}

// --- the happy handshake over the local pipe --------------------------------

#[tokio::test]
async fn the_pipe_door_authenticates_and_subscribes() {
    let dir = temp_data_dir("dial-pipe");
    let token = "synthetic-session-token";
    write_credential(&dir, token);
    let origin = config::machine_id(&dir);

    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;
    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        handshake(&mut door, token, &origin).await
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;

    let _ = std::fs::remove_dir_all(&dir);
}

// --- the refusal propagates verbatim ----------------------------------------

#[tokio::test]
async fn an_auth_refusal_propagates_the_daemons_sentence() {
    let dir = temp_data_dir("dial-refused");
    write_credential(&dir, "synthetic-session-token");

    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;
    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        hello(&mut door).await;
        let auth = parse(door.recv_frame().await.expect("auth frame"));
        let auth_id = auth.id.clone();
        door.send_frame(&response(
            &auth_id,
            false,
            serde_json::json!("The fixed admission sentence."),
        ))
        .await;
    });

    let error = dial_and_subscribe(&dir)
        .await
        .expect_err("a refused handshake fails");
    fake.await.expect("the fake ran");
    assert_eq!(
        error, "The fixed admission sentence.",
        "the daemon's sentence travels unchanged, no executor words added"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// --- the registered target ---------------------------------------------------

#[tokio::test]
async fn the_registered_target_is_used_when_one_exists() {
    let dir = temp_data_dir("dial-remote");
    let token = "synthetic-session-token";
    write_credential(&dir, token);
    let origin = config::machine_id(&dir);

    // A registered target points at the fake's WebSocket listener.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    let target = openbutler_protocol::backend::BackendTarget {
        version: openbutler_protocol::backend::BACKEND_TARGET_VERSION,
        host: address.ip().to_string(),
        port: address.port(),
        device: "executor-test".to_owned(),
        saved_at: "2026-12-10T00:00:00.000Z".to_owned(),
    };
    std::fs::write(
        dir.join("backend.json"),
        serde_json::to_string_pretty(&target).expect("target json"),
    )
    .expect("backend file");

    let fake = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
        let mut door = TestDoor::Ws(Box::new(ws));
        handshake(&mut door, token, &origin).await;
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn retry_sleep_doubles_to_a_thirty_second_ceiling() {
    use std::time::Duration;
    assert_eq!(
        openbutler_daemon::executor::dial::retry_sleep(0),
        Duration::from_secs(1)
    );
    assert_eq!(
        openbutler_daemon::executor::dial::retry_sleep(5),
        Duration::from_secs(30)
    );
    assert_eq!(
        openbutler_daemon::executor::dial::retry_sleep(99),
        Duration::from_secs(30)
    );
}

#[tokio::test]
async fn dial_retries_unreachable_then_subscribes() {
    let dir = temp_data_dir("dial-retry");
    let token = "synthetic-session-token";
    write_credential(&dir, token);
    let origin = config::machine_id(&dir);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    let target = openbutler_protocol::backend::BackendTarget {
        version: openbutler_protocol::backend::BACKEND_TARGET_VERSION,
        host: address.ip().to_string(),
        port: address.port(),
        device: "executor-retry-test".to_owned(),
        saved_at: "2026-12-11T00:00:00.000Z".to_owned(),
    };
    std::fs::write(
        dir.join("backend.json"),
        serde_json::to_string_pretty(&target).expect("target json"),
    )
    .expect("backend file");

    let fake = tokio::spawn(async move {
        // First attempt: take the hello, then drop the door without
        // answering — the dial sees an unreachable door and retries.
        let (stream, _) = listener.accept().await.expect("accept 1");
        let ws = tokio_tungstenite::accept_async(stream).await.expect("ws 1");
        let mut door = TestDoor::Ws(Box::new(ws));
        let _hello = door.recv_frame().await.expect("hello frame");
        drop(door);
        // Second attempt: the full handshake, then the door closes.
        let (stream, _) = listener.accept().await.expect("accept 2");
        let ws = tokio_tungstenite::accept_async(stream).await.expect("ws 2");
        let mut door = TestDoor::Ws(Box::new(ws));
        handshake(&mut door, token, &origin).await;
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_legacy_daemon_refusing_hello_falls_back_to_auth_first() {
    let dir = temp_data_dir("dial-legacy");
    let token = "synthetic-session-token";
    write_credential(&dir, token);
    let origin = config::machine_id(&dir);

    let endpoint = openbutler_daemon::server::socket::endpoint_for(&dir);
    let listener = bind_pipe(&endpoint).await;
    let fake = tokio::spawn(async move {
        let mut door = wait_connected(listener).await;
        // This fake speaks the pre-hello door: hello is refused as an
        // unknown action, then auth and subscribe carry the day.
        let hello_frame = parse(door.recv_frame().await.expect("hello frame"));
        assert_eq!(hello_frame.action, "executor.hello");
        door.send_frame(&response(
            &hello_frame.id,
            false,
            serde_json::json!("Unknown IPC action"),
        ))
        .await;
        let auth = parse(door.recv_frame().await.expect("auth frame after fallback"));
        assert_eq!(auth.action, "auth", "fallback speaks auth first");
        door.send_frame(&response(
            &auth.id,
            true,
            serde_json::json!({ "authenticated": true }),
        ))
        .await;
        let subscribe = parse(door.recv_frame().await.expect("subscribe frame"));
        assert_eq!(subscribe.action, "executor.subscribe");
        assert_eq!(
            subscribe
                .payload
                .get("originId")
                .and_then(serde_json::Value::as_str),
            Some(origin.as_str())
        );
        door.send_frame(&response(
            &subscribe.id,
            true,
            serde_json::json!({ "subscribed": true }),
        ))
        .await;
    });

    let dial_dir = dir.clone();
    let dial = tokio::spawn(async move { dial_and_subscribe(&dial_dir).await });
    fake.await.expect("the fake ran");
    dial.abort();
    let _ = dial.await;

    let _ = std::fs::remove_dir_all(&dir);
}
