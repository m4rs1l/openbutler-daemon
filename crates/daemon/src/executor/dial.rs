//! The dial and the handshake (faz8b task2): connect, authenticate,
//! subscribe this machine's origin, and pump until the door closes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use openbutler_protocol::job::{
    ClassifyRequest, EXECUTOR_HELLO, HelloRequest, JOB_CANCEL, JOB_CLASSIFY, JOB_OFFER, JobOffer,
};
use serde_json::Value;
use tokio::sync::mpsc;

use super::NO_SIGN_IN;
use super::classify::{classify_frame, classify_probe};
use super::credential::{persist_origin_credential, read_credential_token, read_origin_credential};
use super::offer::run_offered_job;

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

/// Why one dial attempt ended: transient unreachability retries
/// with backoff; a refusal (auth, credential, hello) ends the serve
/// with the daemon's sentence unchanged.
enum DialFailure {
    Unreachable,
    Refused(String),
}

/// The wait before retry attempt `attempt` (0-based): 1s doubling to
/// a 30s ceiling, no total cap while the process lives.
pub fn retry_sleep(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs((1u64 << attempt.min(6)).min(30))
}

fn hostname() -> String {
    sysinfo::System::host_name().unwrap_or_default()
}

/// Dials the door, authenticates with the stored session, subscribes
/// this machine's origin, and pumps until the door closes (faz8b
/// task2): `Ok(())` is a clean end, `Err` is a fixed sentence — the
/// daemon's own refusal travels unchanged.
async fn dial_once(data_dir: &Path) -> Result<bool, DialFailure> {
    // The credential fails before any byte leaves (the plan's contract).
    let token = read_credential_token(data_dir)
        .ok_or_else(|| DialFailure::Refused(NO_SIGN_IN.to_owned()))?;
    let mut door = dial_door(data_dir)
        .await
        .map_err(|_| DialFailure::Unreachable)?;

    // Hello first (packaging spec section 7): declare the ranges and
    // capabilities this executor speaks; the daemon answers with the
    // one wire version both sides speak, and every frame after this
    // (auth included) is stamped with it.
    let hello = HelloRequest {
        protocol_min: super::PROTOCOL_MIN,
        protocol_max: super::PROTOCOL_MAX,
        executor_version: env!("CARGO_PKG_VERSION").to_owned(),
        capabilities: vec![
            "classify".to_owned(),
            "cancel".to_owned(),
            "fingerprint".to_owned(),
        ],
    };
    let mut hello_request = openbutler_protocol::envelope::DaemonRequest::new(
        uuid::Uuid::new_v4().simple().to_string(),
        EXECUTOR_HELLO,
    );
    hello_request.payload = serde_json::to_value(&hello)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    door.send_frame(&wire_frame(&hello_request))
        .await
        .map_err(|_| DialFailure::Unreachable)?;
    let hello_answer = door.recv_frame().await.ok_or(DialFailure::Unreachable)?;
    let hello_response: openbutler_protocol::envelope::DaemonResponse =
        serde_json::from_slice(&hello_answer).map_err(|_| {
            DialFailure::Refused("The daemon refused the executor handshake.".to_owned())
        })?;
    let chosen_version = match hello_response {
        openbutler_protocol::envelope::DaemonResponse::Success { result, .. } => result
            .get("chosenVersion")
            .and_then(Value::as_u64)
            .map(|version| version as u32)
            .ok_or_else(|| {
                DialFailure::Refused("The daemon refused the executor handshake.".to_owned())
            })?,
        openbutler_protocol::envelope::DaemonResponse::Failure { error, .. } => {
            if error.contains("No common executor protocol version") {
                return Err(DialFailure::Refused(error));
            }
            // A daemon that predates hello refuses the frame itself:
            // fall through auth-first at the current wire version.
            openbutler_protocol::DAEMON_PROTOCOL_VERSION
        }
    };

    // The handshake leads with `auth` — the same frame the CLI's
    // `authenticate` builds, token inside, nothing else.
    let mut auth = openbutler_protocol::envelope::DaemonRequest::new("auth-handshake", "auth")
        .with("token", token);
    auth.version = chosen_version;
    door.send_frame(&wire_frame(&auth))
        .await
        .map_err(|_| DialFailure::Unreachable)?;
    let answer = door.recv_frame().await.ok_or(DialFailure::Unreachable)?;
    let response: openbutler_protocol::envelope::DaemonResponse = serde_json::from_slice(&answer)
        .map_err(|_| {
        DialFailure::Refused("The daemon sent an unreadable handshake answer.".to_owned())
    })?;
    match response {
        openbutler_protocol::envelope::DaemonResponse::Success { result, .. }
            if result.get("authenticated").and_then(Value::as_bool) == Some(true) => {}
        openbutler_protocol::envelope::DaemonResponse::Failure { error, .. } => {
            // The daemon's sentence, unchanged (the plan's contract).
            return Err(DialFailure::Refused(error));
        }
        _ => {
            return Err(DialFailure::Refused(
                "The daemon refused the executor handshake.".to_owned(),
            ));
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
    .with("originId", origin.clone())
    .with("originLabel", hostname())
    .with(
        "originPlatform",
        format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
    );
    subscribe.version = chosen_version;
    if let Some(credential) = read_origin_credential(data_dir, &origin) {
        subscribe = subscribe.with("originCredential", credential);
    }
    door.send_frame(&wire_frame(&subscribe))
        .await
        .map_err(|_| DialFailure::Unreachable)?;
    let answer = door.recv_frame().await.ok_or(DialFailure::Unreachable)?;
    let response: openbutler_protocol::envelope::DaemonResponse = serde_json::from_slice(&answer)
        .map_err(|_| {
        DialFailure::Refused("The daemon sent an unreadable subscribe answer.".to_owned())
    })?;
    match response {
        openbutler_protocol::envelope::DaemonResponse::Success { result, .. }
            if result.get("subscribed").and_then(Value::as_bool) == Some(true) =>
        {
            // First enrollment: the ack carries the new per-origin
            // credential — persist it before the pump starts, or the
            // next claim can never present it.
            if let Some(credential) = result.get("originCredential").and_then(Value::as_str) {
                persist_origin_credential(data_dir, &origin, credential)
                    .map_err(DialFailure::Refused)?;
            }
        }
        openbutler_protocol::envelope::DaemonResponse::Failure { error, .. } => {
            return Err(DialFailure::Refused(error));
        }
        _ => {
            return Err(DialFailure::Refused(
                "The daemon refused the executor subscription.".to_owned(),
            ));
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
                let running: Vec<String> = registry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .cloned()
                    .collect();
                if let Err(error) = super::lifecycle::write_jobs_state(data_dir, &running) {
                    eprintln!("openbutler-executor: jobs state not written: {error}");
                }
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
    if let Err(error) = super::lifecycle::write_jobs_state(data_dir, &[]) {
        eprintln!("openbutler-executor: jobs state not written: {error}");
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(true)
}

/// Dials, authenticates, subscribes and pumps until the door closes.
/// Transient unreachability retries with backoff — a serve that
/// starts at sign-in, before the daemon or network is ready, must
/// come up unaided — while a refusal ends with the daemon's sentence
/// unchanged.
pub async fn dial_and_subscribe(data_dir: &Path) -> Result<(), String> {
    let mut attempt: u32 = 0;
    loop {
        match dial_once(data_dir).await {
            // A clean pump end means the door closed after a real
            // subscription (daemon restart): redial from the shortest
            // backoff instead of exiting — no autostart flavor
            // restarts a clean exit everywhere, and this serve's job
            // is to stay reachable.
            Ok(_) => {
                attempt = 0;
                tokio::time::sleep(retry_sleep(attempt)).await;
            }
            Err(DialFailure::Refused(sentence)) => return Err(sentence),
            Err(DialFailure::Unreachable) => {
                tokio::time::sleep(retry_sleep(attempt)).await;
                attempt = attempt.saturating_add(1);
            }
        }
    }
}
