//! The daemon's sandbox client: the RPC frame shape, and the invariant
//! that the daemon source tree carries no docker socket path outside
//! the control plane's own transport (spec: "the socket never enters
//! the daemon process or any container").
#![allow(clippy::unwrap_used, clippy::expect_used)]

use openbutler_daemon::sandbox::client::{SandboxClient, plane_url};

#[tokio::test]
async fn the_loopback_url_is_the_pinned_port() {
    assert_eq!(plane_url(), "ws://127.0.0.1:8318");
}

#[tokio::test]
async fn an_unreachable_plane_answers_a_named_error() {
    // Port 1 is reserved and never listens: the client must fail with
    // a sentence that names the plane, never panic.
    let client = SandboxClient::with_url("ws://127.0.0.1:1");
    let error = client
        .sandbox_op(serde_json::Map::new())
        .await
        .expect_err("nothing listens on port 1");
    assert!(error.contains("control plane"), "{error}");
}

/// The synchronous wrapper runs inside dispatch, which lives on a
/// runtime worker: `block_on` there used to panic ("Cannot block the
/// current thread from within a runtime") and take the whole
/// connection with it - account creation answered "daemon closed the
/// connection", the audit row was already written, and no container
/// was ever created. The sync path must return an error, never
/// panic, on whatever thread it is called.
#[tokio::test]
async fn the_sync_wrapper_survives_a_runtime_thread() {
    let client = SandboxClient::with_url("ws://127.0.0.1:1");
    let mut payload = serde_json::Map::new();
    payload.insert("op".to_owned(), serde_json::json!("create"));
    let error = client
        .sandbox_op_sync(payload)
        .expect_err("nothing listens on port 1");
    assert!(error.contains("control plane"), "{error}");
}

/// The knock and the request frame, byte-for-byte: the plane's own
/// admission parser and envelope decoder read exactly this JSON -
/// newline-terminated, the way every door frames its wire (an
/// unterminated frame never completes in the decoder).
#[test]
fn the_frames_are_pinned() {
    use openbutler_daemon::sandbox::client::{knock_frame, request_frame};
    use openbutler_protocol::envelope::DaemonRequest;

    assert_eq!(
        knock_frame("local"),
        format!(
            "{{\"version\":{},\"id\":\"sandbox-knock\",\"action\":\"auth\",\"token\":\"local\"}}\n",
            openbutler_protocol::DAEMON_PROTOCOL_VERSION
        ),
        "the knock shape is the admission contract"
    );
    assert!(
        knock_frame("local").ends_with('\n'),
        "the decoder only completes newline-terminated frames"
    );

    let mut payload = serde_json::Map::new();
    payload.insert("op".to_owned(), serde_json::json!("stop"));
    let request = DaemonRequest {
        version: openbutler_protocol::DAEMON_PROTOCOL_VERSION,
        id: "sandbox-stop".to_owned(),
        action: "sandbox".to_owned(),
        payload,
    };
    let frame = request_frame(&request).expect("serializes");
    let parsed: serde_json::Value = serde_json::from_str(&frame).expect("json");
    assert_eq!(parsed["action"], "sandbox");
    assert_eq!(parsed["id"], "sandbox-stop");
    // The envelope carries the payload's fields flat, the way the
    // plane's handler reads them (`payload.get("op")` on the record).
    assert_eq!(parsed["op"], "stop");
    assert!(
        parsed.get("payload").is_none(),
        "the wire shape is flat, never nested"
    );
}

/// The whole daemon source tree must not mention a docker socket path
/// outside the transport module: the socket lives in the control
/// plane's door, never in the daemon's own code.
#[test]
fn the_daemon_sources_carry_no_docker_socket_path() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut hits = Vec::new();
    walk(&root, &mut hits);
    assert!(
        hits.is_empty(),
        "docker socket paths belong to sandbox::transport only: {hits:?}"
    );
}

fn walk(dir: &std::path::Path, hits: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, hits);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        // The transport's docker module is the one place a socket path lives.
        if path
            .to_string_lossy()
            .replace('\\', "/")
            .ends_with("sandbox/transport/docker.rs")
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for pattern in ["/var/run/docker.sock", "docker_engine", "npipe:"] {
            if text.contains(pattern) {
                hits.push(format!("{}: {pattern}", path.display()));
            }
        }
    }
}
