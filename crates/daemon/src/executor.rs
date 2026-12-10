//! Origin subscriptions: which executor is listening for which origin.
//!
//! In-memory only (spec: remote client executor, faz8a task 3): the
//! registry never persists and never holds secrets — a slot exists
//! exactly while the origin's connection does. One live executor per
//! origin: a newer subscribe displaces the older handle, which closes
//! its channel, so the displaced pump exits on its next receive
//! instead of stealing jobs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use openbutler_protocol::job::{ClassifyAnswer, JobOutput, JobResult};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// The pinned failure for a workspace whose origin never answers
/// (spec: remote client executor, faz8a task 5) — produced at route
/// time and reused verbatim when a classify probe dies mid-flight.
pub const MISSING_ORIGIN_SENTENCE: &str = "The origin machine for this workspace is offline: start its executor with openbutler executor start.";

/// What a subscribed origin's connection carries: the outbound lane the
/// daemon writes commands on, and the three waiter maps the pump
/// completes — job results, streamed output chunks, and classify
/// probes, each keyed the way the pump reads them.
#[derive(Debug, Clone)]
pub struct OriginHandle {
    /// Daemon → origin frames (`job.offer`, `job.cancel`, …). Frames
    /// are newline-terminated JSON, the door's own framing.
    pub to_origin: mpsc::UnboundedSender<Vec<u8>>,
    /// In-flight jobs; the pump completes each on its `job.result`.
    pub pending: Arc<Mutex<HashMap<String, oneshot::Sender<JobResult>>>>,
    /// In-flight output lanes; the pump feeds each `job.output` chunk
    /// until the job's result ends the set.
    pub outputs: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<JobOutput>>>>,
    /// In-flight classify probes keyed by frame id; the pump completes
    /// each on its `job.classify` echo.
    pub probes: Arc<Mutex<HashMap<String, oneshot::Sender<ClassifyAnswer>>>>,
}

/// One slot per origin id.
#[derive(Debug, Default)]
pub struct OriginRegistry {
    slots: Mutex<HashMap<String, OriginHandle>>,
}

impl OriginRegistry {
    /// Registers `handle` for `origin`, displacing any older slot: the
    /// displaced handle drops here, its channel closes, and the old
    /// pump ends — newest wins, never two live executors for one
    /// origin.
    pub fn subscribe(&self, origin: &str, handle: OriginHandle) {
        let displaced = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.insert(origin.to_owned(), handle)
        };
        // Dropping outside the lock: the channel closes as soon as the
        // displaced pump observes it, with no lock held across that.
        drop(displaced);
    }

    /// The live handle for `origin`, if an executor is subscribed.
    pub fn get(&self, origin: &str) -> Option<OriginHandle> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.get(origin).cloned()
    }

    /// Removes the slot when the origin's connection ends.
    pub fn drop_origin(&self, origin: &str) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.remove(origin);
    }

    /// Removes the slot only while it is still `sender`'s — the pump's
    /// exit path. A newer subscribe must never lose its slot to an
    /// older connection's teardown (re-subscribe during disconnect).
    pub fn drop_origin_if_current(&self, origin: &str, sender: &mpsc::UnboundedSender<Vec<u8>>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slots
            .get(origin)
            .is_some_and(|handle| handle.to_origin.same_channel(sender))
        {
            slots.remove(origin);
        }
    }
}

/// Closes every waiter a dead pump owed: the maps drain, each sender
/// drops, and every awaiting call fails immediately instead of waiting
/// out its timeout (spec: a disconnect fails with the pinned sentence).
pub fn drain_waiters(handle: &OriginHandle) {
    handle
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
    handle
        .outputs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
    handle
        .probes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain();
}

/// The process-global registry the connection pump and the job router
/// share — no reference threading through `Host`.
pub fn registry() -> &'static OriginRegistry {
    static REGISTRY: OnceLock<OriginRegistry> = OnceLock::new();
    REGISTRY.get_or_init(OriginRegistry::default)
}

/// Where a call with this workspace origin runs (spec: remote client
/// executor, faz8a task 4).
#[derive(Debug)]
pub enum RouteDecision {
    /// This daemon's own machine — or a legacy record with no origin.
    Local,
    /// A subscribed origin's live pump.
    Remote(OriginHandle),
    /// The origin is known but no executor answered: the caller
    /// produces the pinned missing-origin sentence.
    Offline,
}

/// Picks the backend for a workspace origin. Pure: registry reads
/// only — the daemon's own machine and the empty origins legacy
/// records carry never route remote.
pub fn route_origin(
    origin: &str,
    daemon_origin: &str,
    executors: &OriginRegistry,
) -> RouteDecision {
    if origin.is_empty() || origin == daemon_origin {
        return RouteDecision::Local;
    }
    match executors.get(origin) {
        Some(handle) => RouteDecision::Remote(handle),
        None => RouteDecision::Offline,
    }
}

// --- the origin executor's local lifecycle (faz8b task1) ---------------
//
// The serve owns `executor.lock` for its whole life. The lock is an
// OS advisory lock: the kernel releases it the moment the process
// dies, so a crashed executor can never leave a stale "running"
// behind, and no pid-reuse check is needed to tell the two apart.
// The serve holds `executor.lock` for its life (single instance) and
// records its pid in the plain `executor.pid` (probes and signals).

/// Windows `ERROR_LOCK_VIOLATION` (os error33): opening a file another
/// process holds a byte-range lock on fails with this code. Unix never
/// answers with it — flock does not block the open — so the arm is a
/// no-op there.
const ERROR_LOCK_VIOLATION: i32 = 33;

/// The lock file inside the data directory.
pub fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join("executor.lock")
}

/// What the local lifecycle answers, with the fixed copy each state
/// renders (cause-keyed: one sentence per cause, here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleStatus {
    /// The serve holds the lock; the pid is its display/signaling id.
    Running(u64),
    /// No serve holds the lock (never started, or the process died).
    Stopped,
}

impl LifecycleStatus {
    /// The sentence for this state, on stdout for `--status`.
    pub fn sentence(self) -> String {
        match self {
            LifecycleStatus::Running(pid) => {
                format!("Background executor running (pid {pid}).")
            }
            LifecycleStatus::Stopped => "Background executor is not running.".to_owned(),
        }
    }
}

fn open_lock(data_dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path(data_dir))
}

/// The pid file: plain and readable by every probe. The lock file
/// stays the serve's alone — a held lock file is not safely openable
/// by other processes on every platform, so no probe ever touches it.
pub fn pid_path(data_dir: &Path) -> PathBuf {
    data_dir.join("executor.pid")
}

fn read_pid_file(data_dir: &Path) -> Option<u64> {
    std::fs::read_to_string(pid_path(data_dir))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn write_pid_file(data_dir: &Path, pid: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(pid_path(data_dir), format!("{pid}\n"))
}

/// Whether `pid` is alive AND really this binary — the pid file is
/// data, not proof: a crashed run's leftover and a pid the OS reused
/// for another process both read as false.
fn is_executor_process(pid: u64) -> bool {
    let Ok(mut system) = sysinfo::System::new() else {
        return false;
    };
    let target = sysinfo::Pid::from_u32(pid as u32);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    let Some(process) = system.process(target) else {
        return false;
    };
    let name = process.name().to_string_lossy().to_lowercase();
    name == "openbutlerd" || name == "openbutlerd.exe"
}

/// The status probe: the pid file names the serve and the process is
/// verified — the lock file is never opened here.
pub fn status(data_dir: &Path) -> LifecycleStatus {
    match read_pid_file(data_dir) {
        Some(pid) if is_executor_process(pid) => LifecycleStatus::Running(pid),
        _ => LifecycleStatus::Stopped,
    }
}

/// The serve's entry: take the lock, record the pid, dial the door,
/// authenticate, subscribe, and pump until it closes (faz8b task2).
pub async fn serve(data_dir: &Path) -> Result<(), String> {
    use fs2::FileExt;
    let file = match open_lock(data_dir) {
        Ok(file) => file,
        // Windows denies opening a held lock file at all (os error33,
        // ERROR_LOCK_VIOLATION, or the mapped PermissionDenied): someone
        // else serves — the same refusal, with the pid we recorded.
        Err(error)
            if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION)
                || error.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            let pid = read_pid_file(data_dir).unwrap_or(0);
            return Err(format!(
                "The origin executor is already running (pid {pid})."
            ));
        }
        Err(error) => return Err(format!("the executor lock: {error}")),
    };
    match file.try_lock_exclusive() {
        Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock
                || error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) =>
        {
            let pid = read_pid_file(data_dir).unwrap_or(0);
            return Err(format!(
                "The origin executor is already running (pid {pid})."
            ));
        }
        Err(error) => return Err(format!("the executor lock: {error}")),
        Ok(()) => {}
    }
    write_pid_file(data_dir, u64::from(std::process::id()))
        .map_err(|error| format!("the executor pid: {error}"))?;
    // Hold the lock (`file`) for the whole dial: the pump below is this
    // process's life. A clean end or a refusal both return here; the
    // process exit releases the lock, and the pid file is cleared so
    // the next status reads the truth.
    let result = dial_and_subscribe(data_dir).await;
    let _ = std::fs::remove_file(pid_path(data_dir));
    result
}

/// `--shutdown`: signal the verified serve and clear the pid file.
/// An unverifiable pid (crash leftover, OS reuse) is never signaled.
pub fn shutdown(data_dir: &Path) -> Result<LifecycleStatus, String> {
    let Some(pid) = read_pid_file(data_dir) else {
        return Ok(LifecycleStatus::Stopped);
    };
    if !is_executor_process(pid) {
        let _ = std::fs::remove_file(pid_path(data_dir));
        return Ok(LifecycleStatus::Stopped);
    }
    let Ok(mut system) = sysinfo::System::new() else {
        return Ok(LifecycleStatus::Stopped);
    };
    let target = sysinfo::Pid::from_u32(pid as u32);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    let Some(process) = system.process(target) else {
        let _ = std::fs::remove_file(pid_path(data_dir));
        return Ok(LifecycleStatus::Stopped);
    };
    if !process.kill() {
        let _ = std::fs::remove_file(pid_path(data_dir));
        return Ok(LifecycleStatus::Stopped);
    }
    // Wait for the death to land, then clear the pid file so the next
    // start writes fresh.
    for _ in 0..100 {
        if !is_executor_process(pid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(pid_path(data_dir));
    Ok(LifecycleStatus::Running(pid))
}

// --- the dial and the handshake (faz8b task2) ------------------------------

/// The refusal for a machine that never signed in (faz8b task2,
/// verbatim in the plan).
pub const NO_SIGN_IN: &str =
    "The executor has no sign-in on this machine. Run openbutler login first.";

/// The door the dialer speaks: the local pipe, or the registered
/// target's WebSocket. Both carry the same newline frames.
enum Door {
    #[cfg(windows)]
    Pipe(Box<tokio::net::windows::named_pipe::NamedPipeClient>),
    #[cfg(unix)]
    Pipe(tokio::net::unix::stream::UnixStream),
    Ws(
        Box<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
        >,
    ),
}

impl Door {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        match self {
            #[cfg(windows)]
            Door::Pipe(stream) => {
                use tokio::io::AsyncWriteExt;
                stream
                    .write_all(frame)
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))?;
                stream
                    .flush()
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))
            }
            #[cfg(unix)]
            Door::Pipe(stream) => {
                use tokio::io::AsyncWriteExt;
                stream
                    .write_all(frame)
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))?;
                stream
                    .flush()
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))
            }
            Door::Ws(ws) => {
                use futures_util::SinkExt;
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    String::from_utf8_lossy(frame).into_owned().into(),
                ))
                .await
                .map_err(|error| format!("the executor door: {error}"))
            }
        }
    }

    /// One newline frame, or `None` at EOF (the door closed).
    async fn recv_frame(&mut self) -> Option<Vec<u8>> {
        match self {
            #[cfg(windows)]
            Door::Pipe(stream) => read_newline_frame(stream).await,
            #[cfg(unix)]
            Door::Pipe(stream) => read_newline_frame(stream).await,
            Door::Ws(ws) => {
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
        }
    }
}

async fn read_newline_frame<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = reader.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            return Some(buffer[..newline].to_vec());
        }
    }
}

/// The stored session token — read before any byte leaves this machine.
/// A missing or malformed file is the fixed no-sign-in refusal.
fn read_credential_token(data_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join("credential.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let token = value.get("token")?.as_str()?.to_owned();
    (!token.is_empty()).then_some(token)
}

/// The door this machine dials: the registered target's WebSocket when
/// one exists (the connection rule), the local pipe otherwise.
async fn dial_door(data_dir: &Path) -> Result<Door, String> {
    let unreachable = "The OpenButler daemon is not reachable from this machine.";
    let target_path = data_dir.join("backend.json");
    if target_path.exists() {
        let text = std::fs::read_to_string(&target_path)
            .map_err(|error| format!("the registered target: {error}"))?;
        let target: openbutler_protocol::backend::BackendTarget = serde_json::from_str(&text)
            .map_err(|error| format!("the registered target: {error}"))?;
        let url = format!("ws://{}:{}/ws", target.host, target.port);
        let connected = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio_tungstenite::connect_async(&url),
        )
        .await
        .map_err(|_| unreachable.to_owned())?
        .map_err(|_| unreachable.to_owned())?;
        return Ok(Door::Ws(Box::new(connected.0)));
    }
    let endpoint = openbutler_protocol::endpoint::endpoint_for(data_dir);
    let name = endpoint.socket_name();
    // The daemon may be mid-restart: a short retry covers the gap
    // without hanging an unattended executor.
    #[cfg(windows)]
    {
        for _ in 0..15 {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
                Ok(client) => return Ok(Door::Pipe(Box::new(client))),
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
            }
        }
        Err(unreachable.to_owned())
    }
    #[cfg(unix)]
    {
        for _ in 0..15 {
            match tokio::net::unix::stream::UnixStream::connect(&name).await {
                Ok(stream) => return Ok(Door::Pipe(Box::new(stream))),
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
            }
        }
        Err(unreachable.to_owned())
    }
}

/// One newline frame on the wire.
fn wire_frame(request: &openbutler_protocol::envelope::DaemonRequest) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(request).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// Dials the door, authenticates with the stored session, subscribes
/// this machine's origin, and pumps until the door closes (faz8b
/// task2): `Ok(())` is a clean end, `Err` is a fixed sentence — the
/// daemon's own refusal travels unchanged.
pub async fn dial_and_subscribe(data_dir: &Path) -> Result<(), String> {
    // The credential fails before any byte leaves (the plan's contract).
    let token = read_credential_token(data_dir).ok_or_else(|| NO_SIGN_IN.to_owned())?;
    let mut door = dial_door(data_dir).await?;

    // The handshake leads with `auth` — the same frame the CLI's
    // `authenticate` builds, token inside, nothing else.
    let auth = openbutler_protocol::envelope::DaemonRequest::new("auth-handshake", "auth")
        .with("token", token);
    door.send_frame(&wire_frame(&auth)).await?;
    let answer = door
        .recv_frame()
        .await
        .ok_or_else(|| "The OpenButler daemon is not reachable from this machine.".to_owned())?;
    let response: openbutler_protocol::envelope::DaemonResponse =
        serde_json::from_slice(&answer)
            .map_err(|_| "The daemon sent an unreadable handshake answer.".to_owned())?;
    match response {
        openbutler_protocol::envelope::DaemonResponse::Success { result, .. }
            if result.get("authenticated").and_then(Value::as_bool) == Some(true) => {}
        openbutler_protocol::envelope::DaemonResponse::Failure { error, .. } => {
            // The daemon's sentence, unchanged (the plan's contract).
            return Err(error);
        }
        _ => {
            return Err("The daemon refused the executor handshake.".to_owned());
        }
    }

    // Subscribe with this machine's origin: the id the workspace records
    // carry, so the router's match lands on this connection.
    let origin = crate::config::machine_id(data_dir);
    let subscribe = openbutler_protocol::envelope::DaemonRequest::new(
        uuid::Uuid::new_v4().simple().to_string(),
        openbutler_protocol::job::EXECUTOR_SUBSCRIBE,
    )
    .with("originId", origin);
    door.send_frame(&wire_frame(&subscribe)).await?;
    let answer = door
        .recv_frame()
        .await
        .ok_or_else(|| "The OpenButler daemon is not reachable from this machine.".to_owned())?;
    let response: openbutler_protocol::envelope::DaemonResponse =
        serde_json::from_slice(&answer)
            .map_err(|_| "The daemon sent an unreadable subscribe answer.".to_owned())?;
    match response {
        openbutler_protocol::envelope::DaemonResponse::Success { result, .. }
            if result.get("subscribed").and_then(Value::as_bool) == Some(true) => {}
        openbutler_protocol::envelope::DaemonResponse::Failure { error, .. } => {
            return Err(error);
        }
        _ => {
            return Err("The daemon refused the executor subscription.".to_owned());
        }
    }

    // The pump: frames arrive for Task3's routing; until then a closed
    // door is the clean end of the serve.
    loop {
        if door.recv_frame().await.is_none() {
            return Ok(());
        }
    }
}
