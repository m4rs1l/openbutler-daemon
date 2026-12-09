#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Origin subscriptions: the in-memory registry Tasks 4 and 5 route
//! through (spec: remote client executor, faz8a task 3).

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use common::temp_data_dir;
use openbutler_daemon::dispatch::Host;
use openbutler_daemon::executor::{OriginHandle, OriginRegistry};
use openbutler_daemon::server;
use openbutler_protocol::{DAEMON_PROTOCOL_VERSION, DaemonResponse, validate_response};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// A handle over a bare channel: enough to prove registry behaviour
/// without a socket.
fn handle(tx: mpsc::UnboundedSender<Vec<u8>>) -> OriginHandle {
    OriginHandle {
        to_origin: tx,
        pending: Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<_>>::new())),
        outputs: Arc::new(Mutex::new(
            HashMap::<String, mpsc::UnboundedSender<_>>::new(),
        )),
        probes: Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<_>>::new())),
    }
}

#[test]
fn subscribe_then_get_finds_the_handle_and_drop_clears_it() {
    let registry = OriginRegistry::default();
    let (tx, _rx) = mpsc::unbounded_channel();
    registry.subscribe("machine-a", handle(tx));
    assert!(
        registry.get("machine-a").is_some(),
        "a live subscription is findable"
    );
    registry.drop_origin("machine-a");
    assert!(
        registry.get("machine-a").is_none(),
        "a dropped origin leaves no slot"
    );
}

#[tokio::test]
async fn a_second_subscribe_for_the_same_origin_wins_and_closes_the_first() {
    let registry = OriginRegistry::default();
    let (tx1, mut rx1) = mpsc::unbounded_channel();
    let (tx2, mut rx2) = mpsc::unbounded_channel();
    registry.subscribe("machine-a", handle(tx1));
    registry.subscribe("machine-a", handle(tx2));

    // Newest wins: the registry answers with the second handle, proved
    // by probing through it (the senders themselves are not comparable).
    let got = registry.get("machine-a").expect("still subscribed");
    got.to_origin.send(vec![7]).expect("probe reaches the pump");
    assert_eq!(rx2.recv().await, Some(vec![7]), "the newest handle answers");

    // The displaced handle was dropped by the replacement, so its
    // channel closes - the old pump's next recv returns None and the
    // old connection exits instead of stealing jobs.
    assert!(
        rx1.recv().await.is_none(),
        "the displaced sender was dropped by the replacement"
    );
}

// --- regression: a plain first frame still reaches dispatch -----------------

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

#[tokio::test]
async fn a_plain_first_frame_still_reaches_dispatch() {
    let data_dir = temp_data_dir("executor-plain-first-frame");
    let endpoint = server::socket::endpoint_for(&data_dir);
    let host = Arc::new(Host::new());
    let shutdown = host.subscribe_shutdown();
    let served = tokio::spawn(server::socket::serve(
        endpoint.clone(),
        host.clone(),
        shutdown,
    ));

    // A `status` first frame is not a subscription: it must take the
    // normal dispatch path and answer exactly as before the executor
    // branch existed.
    let mut client = client::connect(&endpoint).await;
    let response: Value = request(
        &mut client,
        r#"{"version":2,"id":"t-plain","action":"status"}"#,
    )
    .await;
    let typed: DaemonResponse = serde_json::from_value(response).expect("envelope");
    validate_response(&typed, DAEMON_PROTOCOL_VERSION).expect("envelope must validate");
    assert!(
        matches!(typed, DaemonResponse::Success { .. }),
        "a plain first frame still dispatches: {typed:?}"
    );

    host.request_shutdown();
    served
        .await
        .expect("server must stop")
        .expect("server must stop cleanly");
    let _ = std::fs::remove_dir_all(&data_dir);
}
