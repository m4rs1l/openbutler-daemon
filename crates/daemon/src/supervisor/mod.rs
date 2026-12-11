//! `openbutlerd supervise` — the control plane that never dies (owner
//! ruling W6, the dockerd / supervisord shape).
//!
//! The supervisor owns the default control-plane port beside the host's
//! own door, admits clients through the same auth plane and the same
//! capability gate, and runs the host lifecycle itself: `start`, `stop`,
//! `restart`, `status`. Two properties make it the door the owner
//! described: it is a SEPARATE process from the host (a port inside the
//! daemon would die with every stop, leaving nobody to answer restart),
//! and it reaches for an API, never a shell.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio_tungstenite::WebSocketStream;

use crate::dispatch::Host;
use crate::start_lock;

mod admission;
mod frame_io;
mod host;
mod lifecycle;
mod sandbox_ops;

pub use host::{restart_host, start_host, stop_host};

#[cfg(test)]
use admission::{Admitted, admit};
#[cfg(test)]
use lifecycle::{lifecycle, lifecycle_with};

/// The socket type this plane answers on: the same WebSocket the host's
/// own door speaks, so one client dial covers both doors.
type PlaneSocket = WebSocketStream<tokio::net::TcpStream>;

/// The supervisor's port: one pinned default from the protocol, not a
/// digit this file owns.
pub const AGENT_PORT: u16 = openbutler_protocol::DEFAULT_CONTROL_PLANE_PORT;

/// Every lifecycle action on this plane carries the host's own key.
pub(super) const LIFECYCLE_CAPABILITY: &str = "host.manage";

/// The actions this plane answers. Each is declared in the protocol
/// catalog, so the client's own declaration gate lets them through; a
/// `stop` with `restart: true` means stop-then-start (the same wire rule
/// the host's own stop arm follows), which is how a dead host comes back.
/// `sandbox` is the container lifecycle: the payload is validated by the
/// pure spec before any transport call.
pub(super) const ACTIONS: [&str; 4] = ["status", "stop", "daemon.disable", "sandbox"];

/// Serve the control plane on its pinned port until the process dies
/// (it should not).
pub async fn serve(data_dir: PathBuf) -> Result<(), String> {
    serve_on(data_dir, AGENT_PORT).await
}

/// Serve on one port; `0` asks the OS for a free one so a test can run
/// beside a real plane.
pub async fn serve_on(data_dir: PathBuf, port: u16) -> Result<(), String> {
    let (listener, _bound) = bind_plane(port).await?;
    serve_listener(listener, data_dir).await
}

/// Binds the plane's socket and hands back the bound port (`0` becomes
/// whatever the OS picked), so a caller can dial what it just opened.
pub async fn bind_plane(port: u16) -> Result<(tokio::net::TcpListener, u16), String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| format!("the control plane could not listen on port {port}: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("the control plane lost its address: {error}"))?
        .port();
    Ok((listener, bound))
}

/// The machine credential file: the control plane's own secret,
/// readable only by this machine's user (the data directory is
/// user-owned), presented by same-machine clients instead of a
/// session token. Loopback TCP proves nothing about the OS user —
/// any local process (or browser code that can dial loopback) can
/// connect — so the peer address alone never mints the machine
/// identity; possession of this file does, the same boundary the
/// 0600 host pipe carries.
pub(crate) fn plane_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join("control-plane.token")
}

/// The machine credential, read back: `None` when no plane has
/// generated one yet (clients then fall back to a named session).
pub(crate) fn read_plane_token(data_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(plane_token_path(data_dir)).ok()?;
    let token = text.trim().to_owned();
    (!token.is_empty()).then_some(token)
}

/// Load-or-generate the machine credential. Generation is exclusive
/// (`create_new`): a racing plane instance reads back the winner's
/// token instead of overwriting it. A failure leaves the plane
/// serving named logins only — the loopback machine arm stays shut.
fn ensure_plane_token(data_dir: &Path) -> Option<String> {
    if let Some(token) = read_plane_token(data_dir) {
        return Some(token);
    }
    let mut bytes = vec![0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    let token = crate::auth::hex_encode(&bytes);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(plane_token_path(data_dir)) {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(token.as_bytes()).ok()?;
            Some(token)
        }
        Err(_) => read_plane_token(data_dir),
    }
}

/// The operator's stop, written when a host is stopped on purpose so the
/// health pass does not undo the decision. `start`/`restart` clear it: a
/// decision to run again supersedes the decision to stay down.
pub fn user_stopped_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("user_stopped")
}

/// Records an operator stop (the `stop` arm, ordinary stop only).
pub fn mark_user_stopped(data_dir: &Path) {
    let _ = std::fs::write(user_stopped_path(data_dir), b"stopped by the operator\\n");
}

/// Forgets the operator stop (any start path).
pub fn clear_user_stopped(data_dir: &Path) {
    let _ = std::fs::remove_file(user_stopped_path(data_dir));
}

/// One health pass: a missing host is (re)started, an answering host is
/// left alone. The plane runs this forever, so a missed boot or a crash
/// still ends with a serving host - the deploy scripts used to provide
/// the first start by hand, and a reboot would find nobody home. An
/// operator's stop is a decision, not a crash: the pass leaves it alone.
async fn heal_once(data_dir: &Path) -> Result<(), String> {
    if user_stopped_path(data_dir).exists() {
        return Ok(());
    }
    if start_lock::host_pid(data_dir).await.is_none() {
        start_host(data_dir).await.map(|_| ())?;
    }
    Ok(())
}

/// Accepts on an already-bound socket, one WebSocket connection at a
/// time, until the process dies.
pub async fn serve_listener(
    listener: tokio::net::TcpListener,
    data_dir: PathBuf,
) -> Result<(), String> {
    let bound = listener
        .local_addr()
        .map_err(|error| format!("the control plane lost its address: {error}"))?
        .port();
    let host = Arc::new(Host::new());
    // A broken store must not take the door with it: the plane reports
    // what it can (status, lifecycle) on defaults and logs the refusal.
    if let Err(error) = host.reload_settings(&data_dir) {
        eprintln!(
            "openbutlerd: settings are unreadable; serving the control plane on defaults: {error}"
        );
    }
    let logger = crate::logging::Logger::for_data_dir(&data_dir);
    host.set_logger(logger.clone());
    // The machine credential exists before the first knock can
    // arrive; without one the loopback machine arm stays shut and
    // only named logins ride this plane.
    let plane_token = ensure_plane_token(&data_dir);
    {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "message".to_owned(),
            json!(format!(
                "control plane started (pid {})",
                std::process::id()
            )),
        );
        logger.info("host.log", fields);
    }
    {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "message".to_owned(),
            json!(format!("control plane listening: 127.0.0.1:{bound}")),
        );
        logger.info("host.log", fields);
    }
    // The host is this plane's reason to exist: boot with it and bring it
    // back whenever it goes missing. The pass is cheap (one probe) and
    // idempotent - a host that is starting refuses noisily and the next
    // pass simply finds it answering.
    {
        let health_dir = data_dir.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if let Err(error) = heal_once(&health_dir).await {
                    eprintln!("openbutlerd: supervisor could not bring the host up: {error}");
                }
            }
        });
    }
    loop {
        let (stream, peer) = listener
            .accept()
            .await
            .map_err(|error| format!("the control plane lost its listener: {error}"))?;
        // Loopback is necessary for the machine credential below but
        // never sufficient: the peer address proves no OS user, so
        // admission still demands the credential file's token.
        let loopback = peer.ip().is_loopback();
        let data_dir = data_dir.clone();
        let host = host.clone();
        let plane_token = plane_token.clone();
        tokio::spawn(async move {
            let _ = admission::handle_connection(
                stream,
                host,
                data_dir,
                loopback,
                plane_token.as_deref(),
            )
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use futures_util::StreamExt;
    use openbutler_protocol::{
        DaemonRequest, DaemonResponse, FrameDecoder, MAX_DAEMON_FRAME_BYTES,
    };
    use serde_json::Value;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::auth::AuthService;
    use crate::dispatch::{self, DispatchState};

    fn state_with(capabilities: &[&str]) -> DispatchState {
        let mut state = DispatchState::new();
        state.set_remote(true);
        state.set_actor("sess-test");
        state.set_user("usr-test");
        state.set_role("admin");
        state.set_capabilities(capabilities.iter().map(ToString::to_string));
        state
    }

    /// A short path on purpose: macOS refuses unix sockets longer than
    /// SUN_LEN, and the platform temp dir overshoots it.
    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::path::PathBuf::from("/tmp").join(format!(
            "ob-supervisor-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The door denies a connection whose role lacks the host's own key -
    /// the same wording as the host's capability gate.
    #[tokio::test]
    async fn the_control_plane_denies_without_the_capability() {
        let dir = temp_data_dir("gate");
        let mut member = state_with(&["sessions.read"]);
        let error = lifecycle(&mut member, &dir, &DaemonRequest::new("t-1", "stop"))
            .await
            .expect_err("a member must not stop the host");
        assert_eq!(error, "Permission denied.");

        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let result = lifecycle(&mut admin, &dir, &DaemonRequest::new("t-2", "status"))
            .await
            .expect("the key opens the door");
        assert_eq!(result["running"], false, "no host in a fresh data dir");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real client crosses the real admission: a knock over a
    /// real WebSocket reaches the handler instead of the first-frame
    /// refusal. The knock once carried no trailing newline, so the
    /// decoder never completed the frame, the admission timed out,
    /// and every account lifecycle op died at the plane with "must
    /// authenticate first".
    #[tokio::test]
    async fn the_clients_knock_reaches_the_handler_over_a_real_socket() {
        let dir = temp_data_dir("knock-e2e");
        let (listener, bound) = bind_plane(0).await.expect("the plane binds");
        let served = tokio::spawn(serve_listener(listener, dir.clone()));
        // The plane generates its machine credential at startup; the
        // client presents exactly that file's token.
        let mut token = None;
        for _ in 0..100 {
            token = read_plane_token(&dir);
            if token.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let client = crate::sandbox::client::SandboxClient::with_token(
            format!("ws://127.0.0.1:{bound}"),
            token.expect("the plane generated its credential"),
        );
        let mut payload = serde_json::Map::new();
        payload.insert("op".to_owned(), serde_json::json!("inspect"));
        payload.insert(
            "name".to_owned(),
            serde_json::json!("openbutler-sandbox-usr-nonexistent"),
        );
        let outcome = client.sandbox_op(payload).await;
        let text = match outcome {
            Ok(value) => format!("{value:?}"),
            Err(error) => error,
        };
        assert!(
            !text.contains("must authenticate first"),
            "the knock reached the handler: {text}"
        );
        served.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The machine's own door: loopback admits the machine only with
    /// the credential from the data directory's token file - the
    /// peer address proves no OS user, so any other token (the old
    /// `local` marker included) falls through to ordinary session
    /// verification and is refused. A remote peer presenting even
    /// the machine credential is refused unchanged: the credential
    /// is loopback-only. The frame is the client's own
    /// `knock_frame(token)`, so client and admission cannot drift.
    #[tokio::test]
    async fn loopback_admits_the_machine_and_a_remote_peer_still_authenticates() {
        let dir = temp_data_dir("loopback");
        let auth = AuthService::new(dir.clone(), crate::auth::SignInGate::default());
        let plane_token = ensure_plane_token(&dir).expect("credential generated");
        let frame = crate::sandbox::client::knock_frame(&plane_token).into_bytes();

        match admit(&auth, &frame, &dir, true, Some(&plane_token)).await {
            Admitted::Ok { identity, .. } => {
                assert_eq!(identity.session.id, "local", "the machine's own id");
                assert!(
                    identity.session.user_id.is_empty(),
                    "no account rides a loopback connection"
                );
            }
            Admitted::Denied { nack } => panic!("the plane credential must admit: {nack:?}"),
        }

        // Any other token on loopback is not the machine: it falls
        // through to session verification and is refused there.
        let guessed = crate::sandbox::client::knock_frame("totally-guessed").into_bytes();
        match admit(&auth, &guessed, &dir, true, Some(&plane_token)).await {
            Admitted::Denied { .. } => {}
            Admitted::Ok { .. } => panic!("an arbitrary loopback token must not mint the machine"),
        }

        match admit(&auth, &frame, &dir, false, Some(&plane_token)).await {
            Admitted::Denied { nack } => {
                let text = serde_json::to_string(&nack).unwrap();
                assert!(
                    text.contains("Sign-in needed"),
                    "a remote credential presentation is refused: {text}"
                );
            }
            Admitted::Ok { .. } => panic!("a remote peer must authenticate"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The plane's own removal: the entry sentence travels in the payload,
    /// and the supervisor names itself so the caller can wait for the exit.
    /// (The delayed exit itself is production-only; see the arm.)
    #[tokio::test]
    async fn uninstall_carries_the_sentence_and_the_supervisor_pid() {
        let dir = temp_data_dir("plane-uninstall");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let result = lifecycle(
            &mut admin,
            &dir,
            &DaemonRequest::new("u-1", "daemon.disable"),
        )
        .await
        .expect("the machine's own removal answers");
        assert!(
            result.get("sentence").and_then(Value::as_str).is_some(),
            "the plane's own sentence rides along: {result}"
        );
        assert_eq!(
            result.get("supervisorPid").and_then(Value::as_u64),
            Some(std::process::id() as u64),
            "the caller learns which process is about to exit"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only catalog-declared names exist on this plane: a forwarded
    /// daemon action - and the retired restart/start names - are refused
    /// by name, never executed.
    #[tokio::test]
    async fn the_control_plane_answers_only_catalogued_actions() {
        let dir = temp_data_dir("actions");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        for action in ["daemon.update", "restart", "start"] {
            match lifecycle(&mut admin, &dir, &DaemonRequest::new("t-1", action)).await {
                Ok(_) => panic!("{action} must be refused"),
                Err(error) => assert!(
                    error.contains(&format!("not {action}")),
                    "the refusal names {action}: {error}"
                ),
            }
        }
        for action in ACTIONS {
            assert!(
                openbutler_protocol::is_known(action),
                "{action} must exist in the protocol catalog"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `stop` with `restart: true` walks the restart path: the spawn is
    /// attempted and the name guard refuses the test binary - proof the
    /// flag reached the lifecycle.
    #[tokio::test]
    async fn stop_with_the_restart_flag_takes_the_restart_path() {
        let dir = temp_data_dir("restart-flag");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let mut request = DaemonRequest::new("t-1", "stop");
        request
            .payload
            .insert("restart".to_owned(), Value::Bool(true));
        let error = lifecycle(&mut admin, &dir, &request)
            .await
            .expect_err("the test binary refuses to spawn as a host");
        assert!(
            error.contains("not openbutlerd"),
            "the restart path was taken and the guard answered: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `status` answers for the host without needing it alive.
    #[tokio::test]
    async fn status_reports_a_down_host() {
        let dir = temp_data_dir("status");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let view = lifecycle(&mut admin, &dir, &DaemonRequest::new("t-1", "status"))
            .await
            .unwrap();
        assert_eq!(view["running"], false);
        assert_eq!(view["daemonPid"], Value::Null);
        assert_eq!(view["port"], AGENT_PORT);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The door end to end, on real sockets: the WebSocket handshake, a
    /// real login through the admission gate, then a status call - the
    /// exact frames the CLI sends, so `restart`'s fallback path is proven
    /// live rather than in a mock.
    #[tokio::test]
    async fn the_control_plane_round_trip_answers_real_frames() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        let dir = temp_data_dir("roundtrip");

        // An account through the host's own dispatch (the empty store
        // makes this first row the admin whatever role it asks for),
        // with the machine identity the pipe admission carries.
        let host = Host::new();
        let mut state = DispatchState::new();
        state.trust_machine_identity();
        let admin = DaemonRequest::new("t-admin", "user.add")
            .with("username", "admin")
            .with("password", "roundtrip-secret-1")
            .with("role", "admin");
        let answer = dispatch::handle(&host, &dir, &mut state, &admin);
        assert!(
            matches!(answer, DaemonResponse::Success { .. }),
            "the admin account exists: {answer:?}"
        );

        // The plane on an OS-picked port, accepting in the background.
        let (listener, port) = bind_plane(0).await.expect("bind the plane");
        let plane_dir = dir.clone();
        tokio::spawn(async move {
            let _ = serve_listener(listener, plane_dir).await;
        });

        // Dial the same way the client does - a WebSocket to /ws.
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .expect("the plane answers the WebSocket handshake");
        let mut decoder = FrameDecoder::new(MAX_DAEMON_FRAME_BYTES);

        // The login frame, byte for byte what `Client::login` sends.
        let mut login = serde_json::to_vec(
            &DaemonRequest::new("t-login", "login")
                .with("username", "admin")
                .with("password", "roundtrip-secret-1")
                .with("device", "roundtrip-device"),
        )
        .expect("encode the login");
        login.push(b'\n');
        ws.send(Message::Binary(login.into()))
            .await
            .expect("send login");
        let greeting = next_frame(&mut ws, &mut decoder).await;
        let greeting: Value = serde_json::from_slice(&greeting).expect("json login answer");
        assert_eq!(greeting["ok"], true, "the admission accepted: {greeting}");
        assert!(
            greeting["result"]["token"].is_string(),
            "a session token came back: {greeting}"
        );

        // A status call over the same socket - the lifecycle the plane
        // exists for.
        let mut status = serde_json::to_vec(&DaemonRequest::new("t-status", "status"))
            .expect("encode the status");
        status.push(b'\n');
        ws.send(Message::Binary(status.into()))
            .await
            .expect("send status");
        let answer = next_frame(&mut ws, &mut decoder).await;
        let answer: Value = serde_json::from_slice(&answer).expect("json status answer");
        assert_eq!(answer["ok"], true, "the status answered: {answer}");
        assert_eq!(
            answer["result"]["running"], false,
            "no host in a fresh data dir: {answer}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing host is started - the pass reaches the spawn (the name
    /// guard refuses the test binary, which is the proof).
    #[tokio::test]
    async fn the_health_pass_reaches_the_spawn_when_no_host_answers() {
        let dir = temp_data_dir("heal-down");
        let error = heal_once(&dir)
            .await
            .expect_err("no host answers in a fresh data dir, so the pass spawns one");
        assert!(
            error.contains("not openbutlerd"),
            "the pass reached the spawn: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host that answers is left alone: the pass probes, hears it, and
    /// spawns nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_health_pass_leaves_an_answering_host_alone() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = temp_data_dir("heal-up");
        let endpoint = openbutler_protocol::endpoint::endpoint_for(&dir);
        let path = match endpoint.target() {
            openbutler_protocol::endpoint::Endpoint::UnixSocket(path) => path.to_owned(),
            other => panic!("expected a unix pipe, got {other:?}"),
        };
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 2048];
                let _ = stream.read(&mut buffer).await;
                let answer = format!(
                    "{{\"ok\":true,\"version\":{},\"id\":\"t\",\"result\":{{\"pid\":999999}}}}\n",
                    openbutler_protocol::DAEMON_PROTOCOL_VERSION
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });

        heal_once(&dir)
            .await
            .expect("an answering host is not an error, and nothing is spawned");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The operator's stop is a decision: with the marker in place the
    /// health pass must not bring the host back - that was the `stop`
    /// that never stuck.
    #[tokio::test]
    async fn the_health_pass_respects_an_operator_stop() {
        let dir = temp_data_dir("stopped");
        mark_user_stopped(&dir);
        assert!(user_stopped_path(&dir).exists(), "the marker is written");

        heal_once(&dir)
            .await
            .expect("a marked stop is not an error");
        assert!(
            user_stopped_path(&dir).exists(),
            "the pass leaves the decision alone"
        );

        // Any start clears it - and the spawn attempt itself proves the
        // start path ran (the guard refuses the test binary).
        let error = start_host(&dir)
            .await
            .expect_err("the test binary refuses to spawn as a host");
        assert!(
            error.contains("not openbutlerd"),
            "the start reached the spawn: {error}"
        );
        assert!(
            !user_stopped_path(&dir).exists(),
            "a start supersedes the stop"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One newline-framed frame off the test socket.
    async fn next_frame(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        decoder: &mut FrameDecoder,
    ) -> Vec<u8> {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(frames) = decoder.append(text.as_bytes())
                        && let Some(frame) = frames.into_iter().next()
                    {
                        return frame;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    if let Ok(frames) = decoder.append(&bytes)
                        && let Some(frame) = frames.into_iter().next()
                    {
                        return frame;
                    }
                }
                Some(Ok(_)) => continue,
                other => panic!("the plane closed early: {other:?}"),
            }
        }
    }

    /// A transport that records what reached it: the seam the payload
    /// rules must pass before any docker call exists.
    /// The recorded shape of one exec that reached the transport:
    /// container name, argv and optional working directory.
    type RecordedExec = (String, Vec<String>, Option<String>);

    #[derive(Default)]
    struct RecordingTransport {
        created: std::sync::Mutex<Vec<String>>,
        started: std::sync::Mutex<Vec<String>>,
        stopped: std::sync::Mutex<Vec<String>>,
        execs: std::sync::Mutex<Vec<RecordedExec>>,
    }

    impl crate::sandbox::SandboxTransport for RecordingTransport {
        fn create<'a>(
            &'a self,
            request: &'a crate::sandbox::CreateRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            self.created.lock().unwrap().push(request.name.clone());
            Box::pin(std::future::ready(Ok(())))
        }
        fn start<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            self.started.lock().unwrap().push(name.to_owned());
            Box::pin(std::future::ready(Ok(())))
        }
        fn stop<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            self.stopped.lock().unwrap().push(name.to_owned());
            Box::pin(std::future::ready(Ok(())))
        }
        fn inspect<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(format!("{{\"name\":\"{name}\"}}"))))
        }
        fn remove<'a>(
            &'a self,
            _name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(())))
        }
        fn exec<'a>(
            &'a self,
            name: &'a str,
            command: &'a [String],
            working_dir: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<crate::sandbox::ExecOutput, String>>
                    + Send
                    + 'a,
            >,
        > {
            self.execs.lock().unwrap().push((
                name.to_owned(),
                command.to_vec(),
                working_dir.map(str::to_owned),
            ));
            Box::pin(std::future::ready(Ok(crate::sandbox::ExecOutput {
                stdout: "ok".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            })))
        }
    }

    fn sandbox_request(payload: serde_json::Value) -> DaemonRequest {
        let mut request = DaemonRequest::new("t-sandbox", "sandbox");
        if let Some(object) = payload.as_object() {
            for (key, value) in object {
                request.payload.insert(key.clone(), value.clone());
            }
        }
        request
    }

    fn valid_create_payload() -> serde_json::Value {
        serde_json::json!({
            "op": "create",
            "name": "openbutler-sandbox-alice",
            "labels": [["openbutler.account", "alice"]],
            "mounts": [{
                "source": "/var/lib/openbutler-sandbox/alice/root",
                "target": "/home/openbutler",
                "readonly": false
            }],
            "privileged": false,
            "network": {"Disabled": null}
        })
    }

    #[tokio::test]
    async fn sandbox_create_reaches_the_transport_after_validation() {
        let dir = temp_data_dir("sandbox-create-ok");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let answer = lifecycle_with(
            &mut admin,
            &dir,
            &sandbox_request(valid_create_payload()),
            &transport,
        )
        .await
        .expect("a valid create is accepted");
        assert_eq!(answer["name"], "openbutler-sandbox-alice");
        assert_eq!(
            *transport.created.lock().unwrap(),
            vec!["openbutler-sandbox-alice".to_owned()],
            "the validated request is what reached the transport"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_create_validates_before_the_transport() {
        let dir = temp_data_dir("sandbox-create-refused");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let mut payload = valid_create_payload();
        payload["privileged"] = serde_json::Value::Bool(true);
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("privileged must refuse");
        assert!(error.contains("privileged"), "{error}");
        assert!(
            transport.created.lock().unwrap().is_empty(),
            "a refused payload never reaches the transport"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_state_mounts_never_reach_the_transport() {
        let dir = temp_data_dir("sandbox-state-mount");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let mut payload = valid_create_payload();
        payload["mounts"][0]["source"] = serde_json::json!("/var/lib/openbutler");
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("a state mount must refuse");
        assert!(error.contains("refused"), "{error}");
        assert!(transport.created.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_needs_the_capability_on_a_remote_connection() {
        let dir = temp_data_dir("sandbox-capability");
        let mut member = state_with(&[]);
        let transport = RecordingTransport::default();
        let error = lifecycle_with(
            &mut member,
            &dir,
            &sandbox_request(valid_create_payload()),
            &transport,
        )
        .await
        .expect_err("a member never reaches the socket");
        assert_eq!(error, "Permission denied.");
        assert!(transport.created.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_stop_refuses_a_foreign_container_name() {
        let dir = temp_data_dir("sandbox-foreign-name");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let payload = serde_json::json!({ "op": "stop", "name": "redis" });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("only sandbox containers are addressable");
        assert!(error.contains("not a sandbox container"), "{error}");
        assert!(transport.stopped.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_plane_binds_loopback_only() {
        let (listener, _port) = bind_plane(0).await.expect("bind the plane");
        assert!(
            listener.local_addr().unwrap().ip().is_loopback(),
            "the control plane is machine-local (spec decision #11)"
        );
    }

    #[tokio::test]
    async fn a_refused_sandbox_op_lands_in_audit_as_failed() {
        let dir = temp_data_dir("sandbox-audit-failed");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let payload = serde_json::json!({ "op": "teleport", "name": "openbutler-sandbox-alice" });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("an unknown op refuses");
        assert!(error.contains("unknown op"), "{error}");
        // The refusal is in the audit chain, with the sentence as code.
        fn scan(dir: &Path, hits: &mut Vec<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    scan(&path, hits);
                } else if let Ok(text) = std::fs::read_to_string(&path)
                    && text.contains("sandbox_lifecycle")
                {
                    hits.push(text);
                }
            }
        }
        let mut hits = Vec::new();
        scan(&dir, &mut hits);
        assert!(
            hits.iter().any(|text| text.contains("\"failed\"")
                && text.contains("teleport openbutler-sandbox-alice")
                && text.contains("unknown op")),
            "the refused op is audited as failed with its sentence: {hits:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_unknown_op_is_refused() {
        let dir = temp_data_dir("sandbox-unknown-op");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let payload = serde_json::json!({ "op": "teleport" });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("only known ops run");
        assert!(error.contains("unknown op"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_exec_routes_the_argv_and_pins_the_bounds() {
        let dir = temp_data_dir("sandbox-exec");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();

        let payload = serde_json::json!({
            "op": "exec",
            "name": "openbutler-sandbox-alice",
            "command": ["sh", "-c", "echo hi"]
        });
        let answer = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect("a bounded argv runs");
        assert_eq!(answer["stdout"], "ok");
        assert_eq!(
            *transport.execs.lock().unwrap(),
            vec![(
                "openbutler-sandbox-alice".to_owned(),
                vec!["sh".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
                None
            )],
            "the validated argv is what reached the transport"
        );

        // A cwd under the workspace mount travels; a foreign one refuses.
        let with_cwd = serde_json::json!({
            "op": "exec",
            "name": "openbutler-sandbox-alice",
            "command": ["pwd"],
            "cwd": "/home/openbutler/src"
        });
        lifecycle_with(&mut admin, &dir, &sandbox_request(with_cwd), &transport)
            .await
            .expect("a mounted cwd runs");
        assert_eq!(
            transport.execs.lock().unwrap().last().unwrap().2,
            Some("/home/openbutler/src".to_owned())
        );
        let bad_cwd = serde_json::json!({
            "op": "exec",
            "name": "openbutler-sandbox-alice",
            "command": ["pwd"],
            "cwd": "/etc"
        });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(bad_cwd), &transport)
            .await
            .expect_err("a foreign cwd refuses");
        assert!(error.contains("cwd must stay under"), "{error}");

        // The bounds: empty, oversized and non-string payloads refuse
        // before the transport sees anything.
        for bad in [
            serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": []}),
            serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": ["sh", 7]}),
            serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": ["sh", ""]}),
        ] {
            let before = transport.execs.lock().unwrap().len();
            let error = lifecycle_with(&mut admin, &dir, &sandbox_request(bad), &transport)
                .await
                .expect_err("the bounds refuse");
            assert!(error.contains("Sandbox exec refused"), "{error}");
            assert_eq!(transport.execs.lock().unwrap().len(), before);
        }

        // A foreign container name never reaches the argv either.
        let error = lifecycle_with(
            &mut admin,
            &dir,
            &sandbox_request(serde_json::json!({"op": "exec", "name": "redis", "command": ["sh"]})),
            &transport,
        )
        .await
        .expect_err("only sandbox containers are addressable");
        assert!(error.contains("not a sandbox container"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
