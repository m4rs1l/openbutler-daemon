//! Origin subscriptions: which executor is listening for which origin.
//!
//! In-memory only (spec: remote client executor, faz8a task 3): the
//! registry never persists and never holds secrets — a slot exists
//! exactly while the origin's connection does. One live executor per
//! origin: a newer subscribe from the **same account** displaces the
//! older handle, which closes its channel, so the displaced pump exits
//! on its next receive instead of stealing jobs. A subscribe from a
//! different account never displaces: the claim the connection proved
//! at admission owns the origin until its pump ends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use openbutler_protocol::job::{
    ClassifyAnswer, ClassifyRequest, JOB_CANCEL, JOB_CLASSIFY, JOB_OFFER, JOB_OUTPUT, JOB_RESULT,
    JobOffer, JobOutput, JobResult, ScopeAnswer,
};
use openbutler_protocol::session::ExecutionHost;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::settings::ApprovalMode;
use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::pipeline::ToolCallContext;
use crate::tool_runtime::workspace_scope::WorkspaceScope;

/// The pinned failure for a workspace whose origin never answers
/// (spec: remote client executor, faz8a task 5) — produced at route
/// time and reused verbatim when a classify probe dies mid-flight.
pub const MISSING_ORIGIN_SENTENCE: &str = "The origin machine for this workspace is offline: start its executor with openbutler executor start.";

/// The output frame cap: chunks never grow past this many bytes
/// (char-boundary safe - see `bounded_chunks`).
const OUTPUT_CHUNK_CHARS: usize = 4096;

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

/// Who claimed an origin: the account whose authenticated connection
/// subscribed it, and that connection's device session. A machine-local
/// (pipe) subscription without sign-in carries the empty account — the
/// pipe's OS-level trust is its identity, and it binds like any other
/// account so a remote claim cannot displace it (or vice versa).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginBinding {
    pub account_id: String,
    pub session_id: String,
}

/// The verdict of one subscribe attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeOutcome {
    /// No slot existed for this origin.
    Fresh,
    /// A live slot from the same account was displaced (reconnect).
    Replaced,
    /// Another account holds this origin: the claim is refused and the
    /// existing slot and binding are untouched.
    Refused,
}

#[derive(Debug, Default)]
struct RegistryInner {
    slots: HashMap<String, OriginHandle>,
    bindings: HashMap<String, OriginBinding>,
}

/// One slot per origin id, each bound to the account that claimed it.
#[derive(Debug, Default)]
pub struct OriginRegistry {
    inner: Mutex<RegistryInner>,
}

impl OriginRegistry {
    /// Registers `handle` for `origin` under `binding`, displacing any
    /// older slot **from the same account**: the displaced handle drops
    /// here, its channel closes, and the old pump ends — never two live
    /// executors for one origin. A claim from a different account is
    /// [`SubscribeOutcome::Refused`] and leaves the slot untouched.
    pub fn subscribe(
        &self,
        origin: &str,
        handle: OriginHandle,
        binding: OriginBinding,
    ) -> SubscribeOutcome {
        let displaced = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = inner.bindings.get(origin)
                && existing.account_id != binding.account_id
            {
                return SubscribeOutcome::Refused;
            }
            let displaced = inner.slots.insert(origin.to_owned(), handle);
            inner.bindings.insert(origin.to_owned(), binding);
            displaced
        };
        // Dropping outside the lock: the channel closes as soon as the
        // displaced pump observes it, with no lock held across that.
        match displaced {
            Some(old) => {
                drop(old);
                SubscribeOutcome::Replaced
            }
            None => SubscribeOutcome::Fresh,
        }
    }

    /// The live handle for `origin`, if an executor is subscribed.
    pub fn get(&self, origin: &str) -> Option<OriginHandle> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.slots.get(origin).cloned()
    }

    /// The account bound to `origin`, if claimed.
    pub fn binding(&self, origin: &str) -> Option<OriginBinding> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.bindings.get(origin).cloned()
    }

    /// Removes the slot (and its binding) when the origin's connection ends.
    pub fn drop_origin(&self, origin: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.slots.remove(origin);
        inner.bindings.remove(origin);
    }

    /// Removes the slot only while it is still `sender`'s — the pump's
    /// exit path. A newer subscribe must never lose its slot to an
    /// older connection's teardown (re-subscribe during disconnect).
    pub fn drop_origin_if_current(&self, origin: &str, sender: &mpsc::UnboundedSender<Vec<u8>>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner
            .slots
            .get(origin)
            .is_some_and(|handle| handle.to_origin.same_channel(sender))
        {
            inner.slots.remove(origin);
            inner.bindings.remove(origin);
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

/// Whether `account_id` may route work to `origin`: the use side of
/// the subscribe binding. A workspace record may name another
/// machine's origin at attach, but calls run only when the record's
/// owner is the account that claimed that origin — a member cannot
/// point its record at a victim's subscribed executor and have jobs
/// run as the victim's OS user. An unbound slot (no recorded claim)
/// keeps the historical route.
pub fn binding_allows(origin: &str, account_id: &str, executors: &OriginRegistry) -> bool {
    match executors.binding(origin) {
        None => true,
        Some(binding) => binding.account_id == account_id,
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
    Pipe(Box<tokio::net::UnixStream>),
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
    // One byte at a time on purpose: a chunk read can return several
    // frames at once (a stream socket coalesces them), and the tail
    // past the first newline would be silently dropped - the next
    // frame the caller waits for would never arrive. Handshake frames
    // are small; this reader serves only that phase.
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

/// The WebSocket stream the door carries (alias keeps the split
/// halves readable).
type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The read half of a split door: the pump's inbound frames arrive
/// here while jobs write on the other half - one socket, two tasks,
/// no lock held across an await (faz8b task3). The leftover bytes
/// between frames live in `buffer` across calls: a stream read can
/// return several frames at once (a unix socket happily coalesces
/// them), and dropping the tail would lose every frame after the
/// first - the Linux failure the e2e job test surfaced.
struct DoorReader {
    inner: DoorReaderInner,
    buffer: Vec<u8>,
}

enum DoorReaderInner {
    #[cfg(windows)]
    Pipe(tokio::io::ReadHalf<Box<tokio::net::windows::named_pipe::NamedPipeClient>>),
    #[cfg(unix)]
    Pipe(tokio::io::ReadHalf<Box<tokio::net::UnixStream>>),
    Ws(futures_util::stream::SplitStream<WsStream>),
}

impl DoorReader {
    fn new(inner: DoorReaderInner) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
        }
    }

    /// One chunk from the inner half, or `None` at EOF (door closed).
    async fn read_chunk(&mut self) -> Option<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        match &mut self.inner {
            #[cfg(windows)]
            DoorReaderInner::Pipe(half) => {
                let mut chunk = [0u8; 4096];
                match half.read(&mut chunk).await {
                    Ok(0) | Err(_) => None,
                    Ok(read) => Some(chunk[..read].to_vec()),
                }
            }
            #[cfg(unix)]
            DoorReaderInner::Pipe(half) => {
                let mut chunk = [0u8; 4096];
                match half.read(&mut chunk).await {
                    Ok(0) | Err(_) => None,
                    Ok(read) => Some(chunk[..read].to_vec()),
                }
            }
            DoorReaderInner::Ws(stream) => {
                use futures_util::StreamExt;
                loop {
                    match stream.next().await {
                        Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                            return Some(text.as_bytes().to_vec());
                        }
                        Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes))) => {
                            return Some(bytes.to_vec());
                        }
                        Some(Ok(_)) => {}
                        _ => return None,
                    }
                }
            }
        }
    }
}

/// The write half: a spawned writer task drains the job frames from an
/// mpsc channel onto the door.
enum DoorWriter {
    #[cfg(windows)]
    Pipe(tokio::io::WriteHalf<Box<tokio::net::windows::named_pipe::NamedPipeClient>>),
    #[cfg(unix)]
    Pipe(tokio::io::WriteHalf<Box<tokio::net::UnixStream>>),
    Ws(futures_util::stream::SplitSink<WsStream, tokio_tungstenite::tungstenite::Message>),
}

impl Door {
    /// One door into its independent halves.
    fn split(self) -> (DoorReader, DoorWriter) {
        use futures_util::StreamExt;
        match self {
            #[cfg(windows)]
            Door::Pipe(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                (
                    DoorReader::new(DoorReaderInner::Pipe(reader)),
                    DoorWriter::Pipe(writer),
                )
            }
            #[cfg(unix)]
            Door::Pipe(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                (
                    DoorReader::new(DoorReaderInner::Pipe(reader)),
                    DoorWriter::Pipe(writer),
                )
            }
            Door::Ws(ws) => {
                let (sink, stream) = (*ws).split();
                (
                    DoorReader::new(DoorReaderInner::Ws(stream)),
                    DoorWriter::Ws(sink),
                )
            }
        }
    }
}

impl DoorReader {
    /// One newline frame, or `None` at EOF (the door closed). Bytes
    /// past the frame stay buffered for the next call.
    async fn recv_frame(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let frame = self.buffer[..newline].to_vec();
                self.buffer.drain(..=newline);
                return Some(frame);
            }
            match self.read_chunk().await {
                Some(chunk) => self.buffer.extend(chunk),
                None => return None,
            }
        }
    }
}

impl DoorWriter {
    /// One newline frame on the wire.
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        match self {
            #[cfg(windows)]
            DoorWriter::Pipe(half) => {
                use tokio::io::AsyncWriteExt;
                half.write_all(frame)
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))?;
                half.flush()
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))
            }
            #[cfg(unix)]
            DoorWriter::Pipe(half) => {
                use tokio::io::AsyncWriteExt;
                half.write_all(frame)
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))?;
                half.flush()
                    .await
                    .map_err(|error| format!("the executor pipe: {error}"))
            }
            DoorWriter::Ws(sink) => {
                use futures_util::SinkExt;
                sink.send(tokio_tungstenite::tungstenite::Message::Text(
                    String::from_utf8_lossy(frame).into_owned().into(),
                ))
                .await
                .map_err(|error| format!("the executor door: {error}"))
            }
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

/// The stored per-origin credential for `origin`, if this machine
/// enrolled it (minted by the daemon at first claim, persisted from
/// the subscribe ack).
fn read_origin_credential(data_dir: &Path, origin: &str) -> Option<String> {
    let text = std::fs::read_to_string(data_dir.join("executor-credential.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value.get("originId").and_then(Value::as_str) != Some(origin) {
        return None;
    }
    value
        .get("credential")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|credential| !credential.is_empty())
}

/// Persists a freshly minted origin credential beside the session
/// credential it arrived with.
fn persist_origin_credential(
    data_dir: &Path,
    origin: &str,
    credential: &str,
) -> Result<(), String> {
    let text = serde_json::json!({ "originId": origin, "credential": credential }).to_string();
    let path = data_dir.join("executor-credential.json");
    write_secret_file(&path, &text)
        .map_err(|error| format!("The origin credential could not be stored: {error}"))
}

fn write_secret_file(path: &Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(text.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, text)
    }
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
            match tokio::net::UnixStream::connect(&name).await {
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
    // carry, so the router's match lands on this connection. The
    // per-origin credential minted at first enrollment travels with
    // it on every later claim.
    let origin = crate::config::machine_id(data_dir);
    let mut subscribe = openbutler_protocol::envelope::DaemonRequest::new(
        uuid::Uuid::new_v4().simple().to_string(),
        openbutler_protocol::job::EXECUTOR_SUBSCRIBE,
    )
    .with("originId", origin.clone());
    if let Some(credential) = read_origin_credential(data_dir, &origin) {
        subscribe = subscribe.with("originCredential", credential);
    }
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
            if result.get("subscribed").and_then(Value::as_bool) == Some(true) =>
        {
            // First enrollment: the ack carries the new per-origin
            // credential — persist it before the pump starts, or the
            // next claim can never present it.
            if let Some(credential) = result.get("originCredential").and_then(Value::as_str) {
                persist_origin_credential(data_dir, &origin, credential)?;
            }
        }
        openbutler_protocol::envelope::DaemonResponse::Failure { error, .. } => {
            return Err(error);
        }
        _ => {
            return Err("The daemon refused the executor subscription.".to_owned());
        }
    }

    // The pump (faz8b task3): the door splits into halves so jobs
    // write while this loop keeps receiving - offers spawn runners,
    // cancels flip their stop flags, and a closed reader is the clean
    // end of the serve.
    let (mut reader, writer) = door.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(frame) = out_rx.recv().await {
            if writer.send_frame(&frame).await.is_err() {
                break;
            }
        }
    });
    let registry: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    loop {
        let Some(bytes) = reader.recv_frame().await else {
            break;
        };
        let Ok(request) =
            serde_json::from_slice::<openbutler_protocol::envelope::DaemonRequest>(&bytes)
        else {
            continue;
        };
        match request.action.as_str() {
            JOB_OFFER => {
                let Ok(offer) = serde_json::from_value::<JobOffer>(Value::Object(request.payload))
                else {
                    continue;
                };
                let stop = Arc::new(AtomicBool::new(false));
                registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(offer.job_id.clone(), stop.clone());
                let data_dir = data_dir.to_owned();
                let out_tx = out_tx.clone();
                let registry = Arc::clone(&registry);
                tokio::spawn(async move {
                    run_offered_job(offer, &data_dir, &out_tx, stop, &registry).await;
                });
            }
            JOB_CLASSIFY => {
                // Scoped-mode routing probes here: the classification
                // is computed where the files are, with this
                // machine's own catalog scope hooks.
                let probe_id = request.id.clone();
                let Ok(probe) =
                    serde_json::from_value::<ClassifyRequest>(Value::Object(request.payload))
                else {
                    continue;
                };
                let answer = classify_probe(&probe, data_dir);
                if let Some(bytes) = classify_frame(&probe_id, answer) {
                    let _ = out_tx.send(bytes).await;
                }
            }
            JOB_CANCEL => {
                // The sender names the job in the frame id (the daemon's
                // own builder); a cancel for an unknown or already
                // finished job changes nothing - the terminal result is
                // the job task's alone.
                if let Some(stop) = registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&request.id)
                {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            // Anything else must not kill the loop.
            _ => {}
        }
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

/// Answers one classify probe with this machine's own catalog scope
/// hooks — classification is computed where the files are (spec).
/// An unknown tool or an unbuildable context answers `Unknown`
/// (fail closed: the gate asks).
fn classify_probe(probe: &ClassifyRequest, data_dir: &Path) -> ScopeAnswer {
    let root = std::fs::canonicalize(&probe.workspace_root)
        .unwrap_or_else(|_| PathBuf::from(&probe.workspace_root));
    let Some(definition) = native_definition(&probe.tool, &root, None) else {
        return ScopeAnswer::Unknown;
    };
    let scratch = crate::config::session_scratch_root(&probe.account, &probe.session_id);
    let Ok(context) = ToolCallContext::new(
        probe.input.clone(),
        ApprovalMode::Workspace,
        root,
        ExecutionHost::Client,
        scratch,
        data_dir.to_path_buf(),
        probe.session_id.clone(),
        None,
    ) else {
        return ScopeAnswer::Unknown;
    };
    let context = context.with_account(probe.account.clone());
    match (definition.scope)(&context) {
        WorkspaceScope::Workspace => ScopeAnswer::Workspace,
        WorkspaceScope::Outside => ScopeAnswer::Outside,
        WorkspaceScope::State => ScopeAnswer::State,
        WorkspaceScope::Unknown => ScopeAnswer::Unknown,
    }
}

/// The classify answer frame, id echoed from the probe it answers.
fn classify_frame(id: &str, answer: ScopeAnswer) -> Option<Vec<u8>> {
    let mut frame = openbutler_protocol::envelope::DaemonRequest::new(id, JOB_CLASSIFY);
    frame.payload = serde_json::to_value(ClassifyAnswer { scope: answer })
        .ok()?
        .as_object()?
        .clone();
    let mut bytes = serde_json::to_vec(&frame).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

/// One offered job on the origin: the catalog tool path runs the
/// call (its shell wrap, process group and self-protected refusals
/// for `execute_command`; the tool's own local implementation for
/// the rest), shell output travels as bounded chunks, the tool's
/// result value rides the terminal frame, and this task alone
/// sends that one terminal result — then deregisters, so a late
/// cancel finds nothing to flip.
async fn run_offered_job(
    offer: JobOffer,
    data_dir: &Path,
    out_tx: &mpsc::Sender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    registry: &Mutex<HashMap<String, Arc<AtomicBool>>>,
) {
    // The offered root is a declaration from the daemon side; this
    // machine validates it where the files are. A root that does not
    // exist here never reaches a process. The approved call's
    // fingerprint is recomputed before spawning: drift between what
    // was approved and what arrived fails the job untouched.
    let drifted = !offer.fingerprint.is_empty()
        && crate::auto_review::approvals::fingerprint(
            &offer.tool,
            &offer.input,
            &offer.workspace_root,
        ) != offer.fingerprint;
    let value = if drifted {
        serde_json::json!({
            "status": "failed",
            "error": "The offered call drifted from its approved form.",
        })
    } else {
        match std::fs::canonicalize(&offer.workspace_root) {
            Ok(root) if root.is_dir() => match native_definition(&offer.tool, &root, None) {
                Some(definition) => {
                    let scratch =
                        crate::config::session_scratch_root(&offer.account, &offer.session_id);
                    // The offer's cwd rides inside the tool input (the
                    // catalog resolves its target from there).
                    let mut input = offer.input.clone();
                    if let Some(cwd) = &offer.cwd
                        && input.get("cwd").is_none()
                        && let Some(object) = input.as_object_mut()
                    {
                        object.insert("cwd".to_owned(), Value::String(cwd.clone()));
                    }
                    match ToolCallContext::new(
                        input,
                        ApprovalMode::Workspace,
                        root,
                        ExecutionHost::Client,
                        scratch,
                        data_dir.to_path_buf(),
                        offer.session_id.clone(),
                        None,
                    ) {
                        Ok(mut context) => {
                            context.timeout_seconds = offer.timeout_seconds;
                            let context = context
                                .with_account(offer.account.clone())
                                .with_stop(Some(stop));
                            (definition.execute)(&context).await
                        }
                        Err(message) => serde_json::json!({
                            "status": "failed",
                            "error": message,
                        }),
                    }
                }
                None => serde_json::json!({
                    "status": "failed",
                    "error": format!("unknown tool `{}`", offer.tool),
                }),
            },
            _ => serde_json::json!({
                "status": "failed",
                "error": "The offered workspace does not exist on this machine.",
            }),
        }
    };

    let mut seq: u64 = 0;
    for stream in ["stdout", "stderr"] {
        let text = value.get(stream).and_then(Value::as_str).unwrap_or("");
        for chunk in bounded_chunks(text, OUTPUT_CHUNK_CHARS) {
            let output = JobOutput {
                job_id: offer.job_id.clone(),
                seq,
                stream: stream.to_owned(),
                chunk,
            };
            let Some(frame) = job_frame(JOB_OUTPUT, &output) else {
                break;
            };
            if out_tx.send(frame).await.is_err() {
                registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&offer.job_id);
                return;
            }
            seq += 1;
        }
    }
    let state = match value.get("status").and_then(Value::as_str).unwrap_or("") {
        "completed" => "finished",
        "stopped" => "cancelled",
        "timed_out" => "timed_out",
        _ => "failed",
    };
    let result = JobResult {
        job_id: offer.job_id.clone(),
        state: state.to_owned(),
        exit_code: value
            .get("exitCode")
            .and_then(Value::as_i64)
            .map(|code| code as i32),
        error: value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned),
        result: Some(Box::new(value)),
    };
    if let Some(frame) = job_frame(JOB_RESULT, &result) {
        let _ = out_tx.send(frame).await;
    }
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&offer.job_id);
}

/// One job frame as the wire spells it: camelCase payload flattened
/// into the envelope, newline-delimited - byte-matching how the
/// daemon's pump parses `job.output` and `job.result`.
fn job_frame<T: Serialize>(action: &str, payload: &T) -> Option<Vec<u8>> {
    let value = serde_json::to_value(payload).ok()?;
    let object = value.as_object()?.clone();
    let mut frame = openbutler_protocol::envelope::DaemonRequest::new(
        uuid::Uuid::new_v4().simple().to_string(),
        action,
    );
    frame.payload = object;
    let mut bytes = serde_json::to_vec(&frame).ok()?;
    bytes.push(b'\n');
    Some(bytes)
}

/// Output split into wire-sized pieces on char boundaries: a frame
/// never cuts a multi-byte character, and no frame grows past the cap.
fn bounded_chunks(text: &str, max_bytes: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(max_bytes);
        while end > 0 && !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (head, tail) = rest.split_at(end);
        chunks.push(head.to_owned());
        rest = tail;
    }
    chunks
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// The offered root is declared by the daemon side; this machine
    /// validates it where the files are. A root that does not exist
    /// here answers failed without ever spawning.
    #[tokio::test]
    async fn an_offered_workspace_that_does_not_exist_here_never_runs() {
        let (tx, mut rx) = mpsc::channel(4);
        let stop = Arc::new(AtomicBool::new(false));
        let registry: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let missing = std::env::temp_dir()
            .join("ob-executor-missing-root-xyzzy")
            .display()
            .to_string();
        let offer = JobOffer {
            job_id: "job-missing-root".to_owned(),
            session_id: "ses-TEST000001".to_owned(),
            seq: 0,
            tool: "execute_command".to_owned(),
            input: serde_json::json!({ "command": "echo must-not-run" }),
            cwd: None,
            workspace_root: missing,
            timeout_seconds: 5,
            account: "usr-TEST000001".to_owned(),
            fingerprint: String::new(),
        };
        run_offered_job(offer, &std::env::temp_dir(), &tx, stop, &registry).await;
        let frame = rx.try_recv().expect("the terminal result frame");
        let request: openbutler_protocol::envelope::DaemonRequest =
            serde_json::from_slice(frame.trim_ascii()).expect("frame parses");
        assert_eq!(request.action, JOB_RESULT);
        assert_eq!(request.payload["state"], "failed");
        let error = request.payload["error"].as_str().expect("error text");
        assert!(error.contains("does not exist"), "error: {error}");
    }

    /// Classification is computed where the files are: the catalog
    /// scope hooks over this machine's own roots answer inside,
    /// outside, and unknown for an unlisted tool.
    #[test]
    fn classify_probe_answers_from_the_local_catalog() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ob-executor-classify-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("root");
        let data = std::env::temp_dir().join(format!(
            "ob-executor-classify-data-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data).expect("data dir");
        let probe = |tool: &str, input: Value| ClassifyRequest {
            tool: tool.to_owned(),
            input,
            cwd: None,
            workspace_root: root.display().to_string(),
            account: "usr-TEST000001".to_owned(),
            session_id: "ses-TEST000001".to_owned(),
        };

        assert_eq!(
            classify_probe(
                &probe("file_read", serde_json::json!({ "path": "hello.txt" })),
                &data
            ),
            ScopeAnswer::Workspace,
            "an inside read classifies inside"
        );
        assert_eq!(
            classify_probe(
                &probe(
                    "execute_command",
                    serde_json::json!({ "command": "cat ../secret" })
                ),
                &data
            ),
            ScopeAnswer::Outside,
            "an escaping shell call classifies outside"
        );
        assert_eq!(
            classify_probe(&probe("no_such_tool", serde_json::json!({})), &data),
            ScopeAnswer::Unknown,
            "an unlisted tool never classifies inside"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data);
    }
}
