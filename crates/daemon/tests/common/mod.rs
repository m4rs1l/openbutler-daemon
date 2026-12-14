//! Shared fixtures for integration tests.
//!
//! One copy of the on-disk builders: every test file that needs a session
//! record or a scratch data directory uses these, so a change to the writer
//! protocol lands in one place.
#![allow(dead_code)] // each test binary uses a subset

use std::fs;
use std::path::{Path, PathBuf};

use openbutler_daemon::dispatch::DispatchState;
use openbutler_protocol::DaemonRequest;
use serde_json::json;

/// The key a test client attached with. Every post-attach action must
/// echo it back (daemon-host.ts L3478).
pub const WORKSPACE_KEY: &str = "/ob/test-workspace";

/// A connection that has already attached but has not opened a chat.
/// Actions outside the pre-attach partition pass the binding gate; the
/// ones that address a chat still answer the connection's own miss.
/// What admission hands a signed-in owner: the remote door, the admin
/// role and every declared capability key — for tests that simulate that
/// moment directly instead of signing in.
pub fn admit_as_admin(state: &mut DispatchState) {
    state.set_remote(true);
    state.set_role("admin");
    state.set_capabilities(
        openbutler_protocol::Capability::ALL
            .iter()
            .map(|key| key.as_str().to_owned()),
    );
}

pub fn bound_state() -> DispatchState {
    let mut state = DispatchState::new();
    state.binding_key = Some(WORKSPACE_KEY.to_owned());
    state
}

/// A connection that has signed in on this machine: the admin
/// account's role and keys, without changing the door. Account-surface
/// tests (attach, sessions) start here - the gate asks every
/// connection for its keys now, and agent work belongs to an account.
pub fn signed_in_state() -> DispatchState {
    let mut state = DispatchState::new();
    state.set_actor("ses-TEST0000001");
    state.set_user("usr-TEST000001");
    state.set_role("admin");
    state.set_capabilities(
        openbutler_protocol::Capability::ALL
            .iter()
            .map(|key| key.as_str().to_owned()),
    );
    state
}

/// A connection that signed in and already attached: the account's
/// keys plus the binding every session-scoped action echoes back.
pub fn attached_state() -> DispatchState {
    let mut state = signed_in_state();
    state.binding_key = Some(WORKSPACE_KEY.to_owned());
    state
}

/// Echoes the connection's stored binding key on a request, the way a
/// real client returns the key `attach` answered with. An explicit key
/// always wins, so gate-refusal tests keep their own value.
pub fn with_binding(state: &DispatchState, mut request: DaemonRequest) -> DaemonRequest {
    if let Some(key) = state.binding_key.as_deref()
        && request.payload.get("bindingKey").is_none()
    {
        request = request.with("bindingKey", json!(key));
    }
    request
}

/// A record as `session-writer.ts` writes it: two-space pretty JSON with a
/// trailing newline and the big arrays last.
pub fn pretty_session(
    id: &str,
    workspace: Option<&str>,
    title: &str,
    has_user_message: bool,
) -> String {
    let workspace_field = match workspace {
        Some(root) => format!("    \"workspaceRoot\": {root:?},\n"),
        None => String::new(),
    };
    format!(
        "{{\n  \"version\": 1,\n  \"id\": \"{id}\",\n  \"title\": \"{title}\",\n  \"createdAt\": \"2026-11-15T20:00:00.000Z\",\n  \"updatedAt\": \"2026-11-15T20:00:00.000Z\",\n  \"lastActivityAt\": \"2026-11-15T20:05:00.000Z\",\n  \"providerId\": \"test-provider\",\n  \"modelId\": \"test-model\",\n{workspace_field}  \"hasUserMessage\": {has_user_message},\n  \"preview\": \"earlier turn\",\n  \"firstUserMessage\": \"start\",\n  \"lastAssistantMessage\": \"done\",\n  \"entries\": [\n    {{\n      \"kind\": \"user\",\n      \"text\": \"start\",\n      \"source\": \"terminal\"\n    }}\n  ],\n  \"conversation\": [\n    {{ \"role\": \"user\", \"content\": \"start\" }}\n  ]\n}}\n"
    )
}

/// A deterministic session id for fixtures: the registry's prefix plus the
/// seed in Crockford base32, nine characters wide. Real ids are random; a test
/// needs the same value twice.
pub fn session_id(seed: u8) -> String {
    const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut value = seed as u32;
    let mut out = [b'0'; 9];
    for slot in out.iter_mut().rev() {
        *slot = CROCKFORD[(value & 31) as usize];
        value >>= 5;
    }
    format!("ses-{}", std::str::from_utf8(&out).expect("ascii"))
}

pub fn write_session(root: &Path, id: &str, body: &str) {
    let dir = root.join("sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{id}.json")), body).unwrap();
}

/// The spelling the host stores for a workspace path: the resolved path
/// with the Windows extended-length prefix removed. A CI runner keeps its
/// temp directory behind an 8.3 short name, so a test that compares the
/// raw spelling fails there and only there.
pub fn canonical_root(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy().into_owned();
    match text.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_owned(),
        None => text,
    }
}

/// One process-wide sweep of abandoned scratch trees. A test that panics or is
/// cancelled cannot remove its directory, and gate runs would otherwise pile
/// thousands of `ob-*` trees in the system temp area. Anything older than a day
/// is by definition not a run in progress.
fn sweep_stale_scratch() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
            return;
        };
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 60 * 60);
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with("ob-") {
                continue;
            }
            let abandoned = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .map(|stamp| stamp < cutoff)
                .unwrap_or(false);
            if abandoned && entry.path().is_dir() {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    });
}

/// A fresh scratch data directory with an empty `sessions` root. Each call
/// gets its own directory — a shared tag+pid path let two parallel tests
/// race one test's cleanup against another's creation (observed as ENOENT
/// on the Linux CI runner).
/// The suite's credential backend is the file document (as in CI,
/// where the workflow sets `OPENBUTLER_KEYS_BACKEND=file`): the
/// native store is machine-global, so tests sharing a provider id
/// would collide in the OS keyring, and tests that seed keys into
/// `config.yaml` would silently miss them. Process-wide, once;
/// a test that needs the native store forces it explicitly after
/// asking for its scratch directory.
pub fn ensure_file_backend() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        openbutler_daemon::keys::force_backend_for_tests(
            openbutler_daemon::keys::BackendKind::File,
        );
    });
}

pub fn temp_data_dir(tag: &str) -> PathBuf {
    ensure_file_backend();
    sweep_stale_scratch();
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let base = std::env::temp_dir().join(format!(
        "ob-test-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("sessions")).unwrap();
    base
}

/// The turn seam's test double: busy on demand, nothing else. One copy for
/// new tests; the per-file doubles in the older suites predate this helper.
#[derive(Clone, Default)]
pub struct RecordingExecutor {
    pub busy: std::sync::Arc<std::sync::Mutex<bool>>,
}

impl openbutler_daemon::agent::TurnExecutor for RecordingExecutor {
    fn spawn_turn(
        self: std::sync::Arc<Self>,
        _session_id: String,
        _request: openbutler_daemon::agent::TurnRequest,
    ) {
    }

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

    fn compact(self: std::sync::Arc<Self>, _session_id: String, _recovery: bool) {}

    fn has_live_session(&self, _session_id: &str) -> bool {
        false
    }

    fn spawn_turn_for_event(
        self: std::sync::Arc<Self>,
        _session_id: String,
        _request: openbutler_daemon::agent::TurnRequest,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(Ok(()));
        rx
    }
}

// --- the doors the fakes speak through (faz8b task2) -------------------------

/// Writes the credential file the CLI's `login` leaves behind.
pub fn write_credential(dir: &Path, token: &str) {
    let body = json!({
        "sessionId": "dev-TEST00001",
        "token": token,
        "expiresAt": "2099-01-01T00:00:00.000Z",
    });
    fs::write(dir.join("credential.json"), body.to_string()).expect("credential");
}

/// One daemon answer as a newline-delimited frame. The two shapes are
/// told apart by which key exists — success carries `result`, failure
/// carries `error`, never both (the daemon's own custom deserializer
/// pins this).
pub fn response(id: &str, ok: bool, body: serde_json::Value) -> Vec<u8> {
    let mut map = serde_json::Map::new();
    map.insert(
        "version".to_owned(),
        json!(openbutler_protocol::DAEMON_PROTOCOL_VERSION),
    );
    map.insert("id".to_owned(), json!(id));
    map.insert("ok".to_owned(), json!(ok));
    if ok {
        map.insert("result".to_owned(), body);
    } else {
        map.insert("error".to_owned(), body);
    }
    let mut frame = serde_json::to_vec(&serde_json::Value::Object(map)).expect("response");
    frame.push(b'\n');
    frame
}

/// One frame from the fake back into a request envelope.
pub fn parse(frame: Vec<u8>) -> DaemonRequest {
    serde_json::from_slice(&frame).expect("frame is a request")
}

/// The WebSocket door speaks messages, not a byte stream: each frame
/// travels as one text message carrying the newline-delimited bytes
/// (the server's `WsStream` adapter reads the same shape).
type WsStream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

pub enum TestDoor {
    #[cfg(windows)]
    Pipe(Box<tokio::net::windows::named_pipe::NamedPipeServer>),
    #[cfg(unix)]
    Pipe(tokio::net::UnixStream),
    Ws(Box<WsStream>),
}

async fn read_frame<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    // One byte at a time on purpose: a chunk read can return several
    // frames at once on a stream socket, and a per-call buffer would
    // silently drop every frame after the first (the Linux e2e
    // failure mode). Test frames are small; correctness beats speed.
    let mut frame = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte).await {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                if byte[0] == b'\n' {
                    return Some(frame);
                }
                frame.push(byte[0]);
            }
        }
    }
}

async fn read_ws_frame(ws: &mut WsStream) -> Option<Vec<u8>> {
    use futures_util::StreamExt;
    let mut buffer = Vec::new();
    loop {
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            return Some(buffer[..newline].to_vec());
        }
        match ws.next().await {
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                buffer.extend_from_slice(text.as_bytes());
            }
            Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes))) => {
                buffer.extend_from_slice(&bytes);
            }
            Some(Ok(_)) => {}
            _ => return None,
        }
    }
}

impl TestDoor {
    pub async fn recv_frame(&mut self) -> Option<Vec<u8>> {
        match self {
            #[cfg(windows)]
            TestDoor::Pipe(stream) => read_frame(stream).await,
            #[cfg(unix)]
            TestDoor::Pipe(stream) => read_frame(stream).await,
            TestDoor::Ws(ws) => read_ws_frame(ws).await,
        }
    }

    pub async fn send_frame(&mut self, frame: &[u8]) {
        use tokio::io::AsyncWriteExt;
        match self {
            #[cfg(windows)]
            TestDoor::Pipe(stream) => {
                stream.write_all(frame).await.expect("write the frame");
                stream.flush().await.expect("flush the frame");
            }
            #[cfg(unix)]
            TestDoor::Pipe(stream) => {
                stream.write_all(frame).await.expect("write the frame");
                stream.flush().await.expect("flush the frame");
            }
            TestDoor::Ws(ws) => {
                use futures_util::SinkExt;
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    String::from_utf8_lossy(frame).into_owned().into(),
                ))
                .await
                .expect("send the frame");
            }
        }
    }
}

/// Answers one executor hello with the version this fake speaks.
pub async fn hello(door: &mut TestDoor) {
    let frame = parse(door.recv_frame().await.expect("hello frame"));
    assert_eq!(
        frame.action, "executor.hello",
        "the handshake leads with hello"
    );
    let id = frame.id.clone();
    door.send_frame(&response(&id, true, json!({ "chosenVersion": 2 })))
        .await;
}

/// The happy handshake both doors speak: hello first, then auth,
/// then subscribe.
pub async fn handshake(door: &mut TestDoor, token: &str, origin: &str) {
    hello(door).await;
    let auth = parse(door.recv_frame().await.expect("auth frame"));
    assert_eq!(auth.action, "auth", "the handshake leads with auth");
    assert_eq!(
        auth.payload
            .get("token")
            .and_then(serde_json::Value::as_str),
        Some(token),
        "the stored token travels inside the frame"
    );
    let auth_id = auth.id.clone();
    door.send_frame(&response(&auth_id, true, json!({ "authenticated": true })))
        .await;

    let subscribe = parse(door.recv_frame().await.expect("subscribe frame"));
    assert_eq!(
        subscribe.action, "executor.subscribe",
        "the subscription follows the handshake"
    );
    assert_eq!(
        subscribe
            .payload
            .get("originId")
            .and_then(serde_json::Value::as_str),
        Some(origin),
        "the origin id is this machine's own identity"
    );
    let subscribe_id = subscribe.id.clone();
    door.send_frame(&response(
        &subscribe_id,
        true,
        json!({ "subscribed": true }),
    ))
    .await;
}

/// Binds the local door without waiting: the fake's task completes the
/// connection when the dialer arrives.
#[cfg(windows)]
pub async fn bind_pipe(
    endpoint: &openbutler_daemon::server::socket::ResolvedEndpoint,
) -> tokio::net::windows::named_pipe::NamedPipeServer {
    tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .create(endpoint.socket_name())
        .expect("bind the pipe")
}

#[cfg(windows)]
pub async fn wait_connected(server: tokio::net::windows::named_pipe::NamedPipeServer) -> TestDoor {
    server.connect().await.expect("the dialer connects");
    TestDoor::Pipe(Box::new(server))
}

#[cfg(unix)]
pub async fn bind_pipe(
    endpoint: &openbutler_daemon::server::socket::ResolvedEndpoint,
) -> tokio::net::UnixListener {
    let name = endpoint.socket_name();
    let path = std::path::Path::new(&name);
    let _ = fs::remove_file(path);
    tokio::net::UnixListener::bind(path).expect("bind the socket")
}

#[cfg(unix)]
pub async fn wait_connected(listener: tokio::net::UnixListener) -> TestDoor {
    let (stream, _) = listener.accept().await.expect("the dialer connects");
    TestDoor::Pipe(stream)
}
