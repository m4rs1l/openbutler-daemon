//! One accepted connection: decode frames in, dispatch, write frames out.
//!
//! The write path is a bounded queue drained by its own task, so a slow or
//! absent reader can never grow host memory (the contract: queued
//! bytes beyond the frame cap disconnect the socket). Read-side failures —
//! malformed JSON, a breached frame cap, EOF — close this connection only.
//!
//! A remote connection passes the admission gate first: its opening frame
//! must be `login` or `auth` (`openbutler_protocol::auth` owns the rules and
//! the wording), answered before dispatch ever runs. A refused, malformed,
//! or silent socket is closed — fail closed, so an open port never holds an
//! unauthenticated connection alive.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openbutler_protocol::auth::{self as auth_plane, AuthSuccess, FirstFrame, LoginSuccess};
use openbutler_protocol::job::{
    ClassifyAnswer, EXECUTOR_SUBSCRIBE, JOB_CLASSIFY, JOB_OUTPUT, JOB_RESULT, JobOutput, JobResult,
};
use openbutler_protocol::payload::check_json_budget;
use openbutler_protocol::{
    DaemonResponse, FrameDecoder, MAX_ADMISSION_FRAME_BYTES, MAX_DAEMON_FRAME_BYTES,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

use crate::auth::{AuthService, ClientSession};
use crate::dispatch::{self, Host};
use crate::executor::{OriginBinding, OriginHandle, SubscribeOutcome};
use crate::store::device_sessions::expires_at_iso;

/// Per-socket outbound budget, mirroring `MAX_QUEUED_OUTPUT_BYTES`.
const MAX_QUEUED_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_FRAMES_PER_READ: usize = 1024;
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How a connection earns the right to reach dispatch.
pub(crate) enum Admission {
    /// Local pipe/socket: no gate, exactly as a local client.
    Local,
    /// Remote TCP: the first frame must pass the admission plane within the
    /// deadline; silence closes the connection.
    Remote { auth_timeout: std::time::Duration },
}

struct RemoteIdentity {
    token: String,
    session: ClientSession,
    /// The display identity admission resolved: the account's username
    /// (raw user id when the lookup fails) and the device label.
    username: String,
    device: String,
}

#[derive(Default)]
struct EventBuffer {
    active: bool,
    frames: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// Tracks this connection's share of `connectedClients`.
struct ClientGuard(Arc<Host>);

impl ClientGuard {
    fn enter(host: &Arc<Host>) -> Self {
        host.client_enter();
        Self(host.clone())
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.client_exit();
    }
}

/// Tracks this connection's roster entry so a host notification never
/// reaches a closed socket (the source removed a socket on close).
struct RosterGuard {
    host: Arc<Host>,
    id: u64,
}

impl Drop for RosterGuard {
    fn drop(&mut self) {
        self.host.clients().unregister(self.id);
    }
}

/// Sends frames to the writer task, enforcing the byte budget first.
#[derive(Clone)]
struct Outbound {
    tx: mpsc::Sender<(Vec<u8>, Option<tokio::sync::oneshot::Sender<()>>)>,
    queued: Arc<AtomicUsize>,
    close: watch::Sender<bool>,
    event_buffer: Arc<Mutex<EventBuffer>>,
}

impl Outbound {
    async fn send(&self, frame: Vec<u8>) -> Result<(), ()> {
        let length = frame.len();
        self.open_budget(length)?;
        if self.tx.send((frame, None)).await.is_err() {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return Err(());
        }
        Ok(())
    }

    /// Queues the frame and waits until the writer task has written it:
    /// the response that triggers a shutdown must be on the wire first
    /// (the source's `writeResponse` before `setImmediate(requestStop)`).
    async fn send_confirmed(&self, frame: Vec<u8>) -> Result<(), ()> {
        let length = frame.len();
        self.open_budget(length)?;
        let (ack, wait) = tokio::sync::oneshot::channel();
        if self.tx.send((frame, Some(ack))).await.is_err() {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return Err(());
        }
        if wait.await.is_err() {
            self.close.send_replace(true);
            return Err(());
        }
        Ok(())
    }

    fn open_budget(&self, length: usize) -> Result<(), ()> {
        let previous = self.queued.fetch_add(length, Ordering::SeqCst);
        if previous + length > MAX_QUEUED_OUTPUT_BYTES {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return Err(());
        }
        Ok(())
    }

    fn begin_event_buffer(&self) {
        let mut buffer = self
            .event_buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        buffer.active = true;
        buffer.frames.clear();
        buffer.bytes = 0;
    }

    async fn flush_event_buffer(&self) -> Result<(), ()> {
        loop {
            let frame = {
                let mut buffer = self
                    .event_buffer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(frame) = buffer.frames.pop_front() else {
                    buffer.active = false;
                    buffer.bytes = 0;
                    return Ok(());
                };
                buffer.bytes = buffer.bytes.saturating_sub(frame.len());
                frame
            };
            self.send(frame).await?;
        }
    }
}

/// The fan-out seam: the same bounded queue the response path uses,
/// without the await (a publish must never block on a writer task).
impl crate::dispatch::fanout::EventSink for Outbound {
    fn try_send(&self, frame: Vec<u8>) -> bool {
        let length = frame.len();
        {
            let mut buffer = self
                .event_buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if buffer.active {
                if buffer.bytes.saturating_add(length) > MAX_QUEUED_OUTPUT_BYTES {
                    self.close.send_replace(true);
                    return false;
                }
                buffer.bytes += length;
                buffer.frames.push_back(frame);
                return true;
            }
        }
        let previous = self.queued.fetch_add(length, Ordering::SeqCst);
        if previous + length > MAX_QUEUED_OUTPUT_BYTES {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return false;
        }
        if self.tx.try_send((frame, None)).is_err() {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return false;
        }
        true
    }
}

pub async fn run<S>(stream: S, host: Arc<Host>, data_dir: PathBuf, admission: Admission)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Some(_permit) = host.try_acquire_connection() else {
        return;
    };
    let _guard = ClientGuard::enter(&host);
    serve_connection(stream, host, data_dir, admission).await;
}

async fn serve_connection<S>(stream: S, host: Arc<Host>, data_dir: PathBuf, admission: Admission)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<(Vec<u8>, Option<tokio::sync::oneshot::Sender<()>>)>(64);
    let queued = Arc::new(AtomicUsize::new(0));
    let (close_tx, mut close_rx) = watch::channel(false);

    let write_budget = queued.clone();
    let writer_task = tokio::spawn(async move {
        while let Some((frame, ack)) = rx.recv().await {
            let written = tokio::time::timeout(WRITE_TIMEOUT, async {
                writer.write_all(&frame).await?;
                // A buffered transport (the WebSocket) only puts bytes on the
                // wire when flushed; a TCP write already did.
                writer.flush().await
            })
            .await;
            if !matches!(written, Ok(Ok(()))) {
                break;
            }
            write_budget.fetch_sub(frame.len(), Ordering::SeqCst);
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
        let _ = tokio::time::timeout(WRITE_TIMEOUT, writer.shutdown()).await;
    });

    let outbound = Outbound {
        tx,
        queued,
        close: close_tx,
        event_buffer: Arc::new(Mutex::new(EventBuffer::default())),
    };
    // One sink shared by dispatch and the host roster: the stop broadcast
    // skips the requester by pointer identity, so both must be the same Arc.
    let sink: crate::dispatch::fanout::SharedSink = Arc::new(outbound.clone());
    let door = match admission {
        Admission::Remote { .. } => crate::dispatch::clients::Door::Tcp,
        Admission::Local => crate::dispatch::clients::Door::Pipe,
    };
    let roster_id = host.clients().register(sink.clone(), door);
    let roster = RosterGuard {
        host: host.clone(),
        id: roster_id,
    };

    let mut decoder = FrameDecoder::new(MAX_DAEMON_FRAME_BYTES);
    let mut admission_decoder = FrameDecoder::new(MAX_ADMISSION_FRAME_BYTES);
    let mut buffer = vec![0u8; 16 * 1024];
    let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
    // The chat this connection carries between requests (`session.load`).
    let mut dispatch_state = dispatch::DispatchState::new();
    dispatch_state.set_roster_id(roster_id);
    // Every frame this connection may publish (`attach` subscribes it).
    dispatch_state.set_sink(sink);

    let auth = AuthService::new(data_dir.clone(), host.sign_in().clone());
    let mut remote_identity = None;
    if let Admission::Remote { auth_timeout } = admission {
        dispatch_state.set_remote(true);
        let admission = async {
            let frame = next_frame(
                &mut reader,
                &mut admission_decoder,
                &mut buffer,
                &mut pending,
            )
            .await?;
            admit(&auth, &frame, &outbound, &data_dir, "tcp").await
        };
        remote_identity = tokio::time::timeout(auth_timeout, admission)
            .await
            .unwrap_or(None);
        if remote_identity.is_none() {
            return {
                drop(dispatch_state);
                // The roster's sink clone keeps the writer's channel open:
                // it must leave before the join or the join never returns.
                drop(roster);
                drop_connection(outbound, writer_task).await
            };
        }
        if let Some(identity) = &remote_identity {
            dispatch_state.set_actor(identity.session.id.clone());
            dispatch_state.set_user(identity.session.user_id.clone());
            // The account's role and keys ride the connection; a store
            // failure leaves them empty, and the gate denies by default.
            if let Ok((role, capabilities)) = crate::auth::UserStore::new(&data_dir)
                .role_and_capabilities(&identity.session.user_id)
            {
                dispatch_state.set_role(&role);
                dispatch_state.set_capabilities(capabilities);
            }
            // Admission resolved who this connection is: the roster keeps
            // it for the status screen's `session` row and attachment list.
            host.clients().identify(
                roster_id,
                Some(&identity.username),
                Some(&identity.device),
                None,
            );
            host.clients()
                .identify_account(roster_id, &identity.session.user_id);
        }
        let tail = admission_decoder.pending().to_vec();
        if !tail.is_empty() && decoder.append(&tail).is_err() {
            drop(dispatch_state);
            drop(roster);
            drop_connection(outbound, writer_task).await;
            return;
        }
    } else {
        // The host pipe carries the machine's own identity: every key,
        // the same set the status screen shows for an admin session.
        dispatch_state.trust_machine_identity();
        // ...and a `login` opening frame is the same admission the
        // remote socket and the control plane run: the account is
        // verified, a session is minted, and this connection then
        // speaks for that account. Any other opening frame is the
        // pipe's historical first request - it waits in the queue the
        // main loop below already drains.
        let opening = next_frame(&mut reader, &mut decoder, &mut buffer, &mut pending).await;
        if let Some(frame) = opening {
            if opens_with_admission(&frame) {
                let Some(identity) = admit(&auth, &frame, &outbound, &data_dir, "pipe").await
                else {
                    // The refusal is already on the wire; the door
                    // closes the way the remote one does.
                    drop(dispatch_state);
                    drop(roster);
                    drop_connection(outbound, writer_task).await;
                    return;
                };
                dispatch_state.set_actor(identity.session.id.clone());
                dispatch_state.set_user(identity.session.user_id.clone());
                // The machine set this connection carried is gone the
                // moment an account signs in: clear before loading,
                // so a store failure leaves the account with nothing
                // (fail closed, like the remote door) — never with
                // the machine's admin keys under a member's name.
                dispatch_state.set_role("");
                dispatch_state.set_capabilities(Vec::<String>::new());
                // The account's role and keys ride the connection the
                // way the remote door loads them: whoami and the
                // status screen read them for a signed-in pipe too.
                if let Ok((role, capabilities)) = crate::auth::UserStore::new(&data_dir)
                    .role_and_capabilities(&identity.session.user_id)
                {
                    dispatch_state.set_role(&role);
                    dispatch_state.set_capabilities(capabilities);
                }
                remote_identity = Some(identity);
            } else {
                pending.push_front(frame);
            }
        }
        if let Some(identity) = &remote_identity {
            // Admission resolved who this connection is: the roster keeps
            // it for the status screen's `session` row.
            host.clients().identify(
                roster_id,
                Some(&identity.username),
                Some(&identity.device),
                None,
            );
            host.clients()
                .identify_account(roster_id, &identity.session.user_id);
        } else {
            // The pipe states no user or device: the screen shows the machine
            // identity for it.
            host.clients().identify(roster_id, Some(""), Some(""), None);
        }
    }

    // The executor door (spec: remote client executor, faz8a task 3):
    // an origin whose first frame subscribes turns this connection into
    // its pump — outbound commands ride the writer, `job.result` frames
    // complete pending jobs. Any other first frame joins the queue the
    // main loop below already drains, exactly as before.
    if let Some(frame) = next_frame(&mut reader, &mut decoder, &mut buffer, &mut pending).await {
        let subscribed = serde_json::from_slice::<openbutler_protocol::DaemonRequest>(&frame)
            .ok()
            .filter(|request| request.action == EXECUTOR_SUBSCRIBE)
            .and_then(|request| {
                let origin = request.payload.get("originId")?.as_str()?.to_owned();
                (!origin.is_empty() && origin.len() <= 64 && origin.is_ascii())
                    .then_some((request, origin))
            });
        if let Some((request, origin)) = subscribed {
            let (tx, mut rx) = mpsc::unbounded_channel();
            // A clone for ownership checks: a newer subscribe must never
            // lose its slot to this connection's exit.
            let mine = tx.clone();
            let pending_jobs: Arc<Mutex<HashMap<String, oneshot::Sender<JobResult>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let output_jobs: Arc<
                Mutex<HashMap<String, mpsc::UnboundedSender<openbutler_protocol::job::JobOutput>>>,
            > = Arc::new(Mutex::new(HashMap::new()));
            let probe_jobs: Arc<
                Mutex<HashMap<String, oneshot::Sender<openbutler_protocol::job::ClassifyAnswer>>>,
            > = Arc::new(Mutex::new(HashMap::new()));
            // The claim binds to the admission identity: the remote
            // account and device session that authenticated this
            // connection, or the empty machine account on the trusted
            // pipe. Another account's live claim is never displaced.
            let binding = match &remote_identity {
                Some(identity) => OriginBinding {
                    account_id: identity.session.user_id.clone(),
                    session_id: identity.session.id.clone(),
                },
                None => OriginBinding {
                    account_id: String::new(),
                    session_id: String::new(),
                },
            };
            let claim_account = binding.account_id.clone();
            // Durable enrollment, checked before the live slot: the
            // first claim mints the per-origin credential (returned
            // in the ack, stored hashed); later claims must present
            // it. A refusal here never reaches the registry.
            let origin_store = crate::store::executor_origins::ExecutorOriginStore::new(&data_dir);
            let presented = request
                .payload
                .get("originCredential")
                .and_then(Value::as_str);
            let (enrolled_credential, claim_refusal) =
                match origin_store.claim(&origin, &claim_account, presented) {
                    Ok(crate::store::executor_origins::ClaimOutcome::Enrolled(credential)) => {
                        (Some(credential), None)
                    }
                    Ok(crate::store::executor_origins::ClaimOutcome::Existing) => (None, None),
                    Ok(crate::store::executor_origins::ClaimOutcome::RefusedAccount) => (
                        None,
                        Some("That origin is already claimed by another account."),
                    ),
                    Ok(crate::store::executor_origins::ClaimOutcome::RefusedCredential) => {
                        (None, Some("The origin credential was refused."))
                    }
                    Err(_) => (None, Some("The origin could not be claimed.")),
                };
            if let Some(sentence) = claim_refusal {
                let _ = reply(&outbound, dispatch::envelope_failure(&request.id, sentence)).await;
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await;
                return;
            }
            // The ack rides the same envelope every door uses; computed
            // before the subscribe so a serialization failure (which
            // cannot happen for a Value payload) leaves no slot behind
            // (and a just-minted enrollment is rolled back below).
            let mut ack_payload = serde_json::json!({ "subscribed": true });
            if let Some(credential) = &enrolled_credential {
                ack_payload["originCredential"] = serde_json::json!(credential);
            }
            let ack = serde_json::to_vec(&dispatch::envelope_success(&request.id, ack_payload))
                .map(|mut bytes| {
                    bytes.push(b'\n');
                    bytes
                });
            let Ok(ack) = ack else {
                if enrolled_credential.is_some() {
                    let _ = origin_store.revoke(&origin, &claim_account);
                }
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await;
                return;
            };
            let outcome = crate::executor::registry().subscribe(
                &origin,
                OriginHandle {
                    to_origin: tx,
                    pending: pending_jobs.clone(),
                    outputs: output_jobs.clone(),
                    probes: probe_jobs.clone(),
                },
                binding,
            );
            if outcome == SubscribeOutcome::Refused {
                if enrolled_credential.is_some() {
                    let _ = origin_store.revoke(&origin, &claim_account);
                }
                let _ = reply(
                    &outbound,
                    dispatch::envelope_failure(
                        &request.id,
                        "That origin is already claimed by another account.",
                    ),
                )
                .await;
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await;
                return;
            }
            if outbound.send_confirmed(ack).await.is_err() {
                crate::executor::registry().drop_origin_if_current(&origin, &mine);
                if enrolled_credential.is_some() {
                    let _ = origin_store.revoke(&origin, &claim_account);
                }
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await;
                return;
            }
            // The pump: commands out, job results in, until the socket
            // ends or a newer subscribe displaces this origin. The
            // admission session is re-verified on every inbound job
            // frame and on this lease tick, so a disabled, removed or
            // revoked account's subscription ends within one lease even
            // while idle — the main loop's per-frame verify, carried
            // into the pump (a machine-local pipe subscription holds no
            // session to re-verify and is trusted by the door itself).
            let mut lease = tokio::time::interval(Duration::from_secs(30));
            lease.tick().await;
            loop {
                tokio::select! {
                    changed = close_rx.changed() => {
                        if changed.is_err() || *close_rx.borrow() {
                            break;
                        }
                    }
                    _ = lease.tick() => {
                        if !pump_session_valid(&auth, &remote_identity).await {
                            break;
                        }
                    }
                    frame = next_frame(&mut reader, &mut decoder, &mut buffer, &mut pending) => {
                        let Some(frame) = frame else { break };
                        if !pump_session_valid(&auth, &remote_identity).await {
                            break;
                        }
                        // Only job frames belong to the pump; anything
                        // else is not this connection's business.
                        if let Ok(request) = serde_json::from_slice::<openbutler_protocol::DaemonRequest>(&frame) {
                            match request.action.as_str() {
                                JOB_RESULT => {
                                    if let Ok(result) = serde_json::from_value::<JobResult>(Value::Object(request.payload)) {
                                        let sender = pending_jobs
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .remove(&result.job_id);
                                        let _ = sender.map(|sender| sender.send(result));
                                    }
                                }
                                JOB_OUTPUT => {
                                    if let Ok(output) = serde_json::from_value::<JobOutput>(Value::Object(request.payload)) {
                                        let sender = output_jobs
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .get(&output.job_id)
                                            .cloned();
                                        let _ = sender.map(|sender| sender.send(output));
                                    }
                                }
                                JOB_CLASSIFY => {
                                    if let Ok(answer) = serde_json::from_value::<ClassifyAnswer>(Value::Object(request.payload)) {
                                        let sender = probe_jobs
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .remove(&request.id);
                                        let _ = sender.map(|sender| sender.send(answer));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    outbound_frame = rx.recv() => {
                        let Some(frame) = outbound_frame else {
                            // Every sender dropped: a newer subscribe
                            // displaced this origin (the slot already
                            // belongs to the newer connection).
                            break;
                        };
                        if outbound.send(frame).await.is_err() {
                            break;
                        }
                    }
                }
            }
            // Ownership-checked: this exit must never remove a newer
            // connection's slot (re-subscribe during disconnect).
            crate::executor::registry().drop_origin_if_current(&origin, &mine);
            // The pump owed these waiters nothing more: close them so
            // every awaiting call fails now, not at its timeout (the
            // pinned sentence on the other side).
            pending_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain();
            output_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain();
            probe_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain();
            drop(dispatch_state);
            drop(roster);
            drop_connection(outbound, writer_task).await;
            return;
        }
        pending.push_front(frame);
    }

    loop {
        let frame = tokio::select! {
            _ = close_rx.changed() => {
                if *close_rx.borrow() {
                    break;
                }
                continue;
            }
            frame = next_frame(&mut reader, &mut decoder, &mut buffer, &mut pending) => frame,
        };
        let Some(frame) = frame else { break };
        if check_json_budget(&frame).is_err() {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await
            };
        }
        let Ok(request) = serde_json::from_slice::<openbutler_protocol::DaemonRequest>(&frame)
        else {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await
            };
        };
        if let Some(identity) = &remote_identity {
            let valid = match auth.verify(&identity.token).await {
                Ok(Some(current)) => current.id == identity.session.id,
                _ => false,
            };
            if !valid {
                break;
            }
        }
        let buffer_events = request.action == "attach";
        if buffer_events {
            outbound.begin_event_buffer();
        }
        let response = dispatch::handle(&host, &data_dir, &mut dispatch_state, &request);
        let Ok(mut bytes) = serde_json::to_vec(&response) else {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await
            };
        };
        bytes.push(b'\n');
        // The response is confirmed written before anything it triggers
        // happens: a stop's shutdown must never beat its own ack (the
        // source wrote the response, then asked for the stop next tick).
        if outbound.send_confirmed(bytes).await.is_err() {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await
            };
        }
        // Events an action queued behind its answer (the attach snapshot
        // event) go out only after the response is on the wire.
        for frame in dispatch_state.take_pending_events() {
            if outbound.send(frame).await.is_err() {
                return {
                    drop(dispatch_state);
                    drop(roster);
                    drop_connection(outbound, writer_task).await
                };
            }
        }
        if buffer_events && outbound.flush_event_buffer().await.is_err() {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(outbound, writer_task).await
            };
        }
        if outbound.tx.is_closed() {
            break; // writer task ended: the peer is gone
        }
        // A stop/restart asked for the end only after its ack went out.
        if dispatch_state.take_shutdown_request() {
            host.request_shutdown();
            break;
        }
    }
    drop(dispatch_state);
    drop(roster);
    drop_connection(outbound, writer_task).await;
}

/// Yields the next complete frame, reading until the decoder has one.
/// `None` means EOF or a breached frame cap — the caller closes.
async fn next_frame<R>(
    reader: &mut R,
    decoder: &mut FrameDecoder,
    buffer: &mut [u8],
    pending: &mut VecDeque<Vec<u8>>,
) -> Option<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    loop {
        if let Some(frame) = pending.pop_front() {
            return Some(frame);
        }
        let read = reader.read(buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        let frames = decoder.append(&buffer[..read]).ok()?;
        if frames.len() > MAX_FRAMES_PER_READ {
            return None;
        }
        pending.extend(frames);
    }
}

/// Whether an opening frame is an admission frame - `login` (sign in
/// now) or `auth` (present the session an earlier sign-in issued) -
/// the same classification the remote socket and the control plane
/// run on their first frame. The pipe admits both: a sign-in binds
/// the connection, a stored session carries it back on the next one.
fn opens_with_admission(frame: &[u8]) -> bool {
    auth_plane::parse_admission_frame(frame).is_some_and(|parsed| {
        matches!(
            parsed.classify(),
            FirstFrame::Login { .. } | FirstFrame::Auth { .. }
        )
    })
}

/// Whether a pump's admission session still verifies — the main loop's
/// per-frame check, reused at the pump's lease ticks and inbound job
/// frames. A machine-local subscription (no signed-in identity) holds
/// no session and needs none.
async fn pump_session_valid(auth: &AuthService, identity: &Option<RemoteIdentity>) -> bool {
    match identity {
        Some(identity) => {
            matches!(auth.verify(&identity.token).await, Ok(Some(current)) if current.id == identity.session.id)
        }
        None => true,
    }
}

/// The admission verdict for one opening frame: answer with the fixed
/// wording and retain the verified identity for per-request revalidation.
/// `source` names the door in the audit chain (`tcp` / `pipe`).
async fn admit(
    auth: &AuthService,
    frame: &[u8],
    outbound: &Outbound,
    data_dir: &std::path::Path,
    source: &str,
) -> Option<RemoteIdentity> {
    if check_json_budget(frame).is_err() {
        return None;
    }
    let Some(frame) = auth_plane::parse_admission_frame(frame) else {
        let _ = reply(
            outbound,
            dispatch::envelope_failure("", auth_plane::REMOTE_FIRST_FRAME_REFUSED),
        )
        .await;
        return None;
    };
    match frame.classify() {
        FirstFrame::Login {
            id,
            username,
            password,
        } => {
            let device = frame.device_label();
            match auth.login(username, password, &device).await {
                Ok(issued) => {
                    let token = issued.token.clone();
                    let session = ClientSession {
                        id: issued.id.clone(),
                        user_id: issued.user_id.clone(),
                        expires_at_ms: issued.expires_at_ms,
                    };
                    let expires_at = expires_at_iso(&issued);
                    let result = serde_json::to_value(LoginSuccess {
                        device_id: issued.id,
                        token: token.clone(),
                        expires_at,
                    })
                    .unwrap_or(Value::Null);
                    reply(outbound, dispatch::envelope_success(id, result))
                        .await
                        .ok()?;
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.login",
                            actor: &session.id,
                            user: &session.user_id,
                            target: &device,
                            result: "ok",
                            code: "",
                            source,
                        },
                    );
                    Some(RemoteIdentity {
                        token,
                        session,
                        username: username.to_owned(),
                        device,
                    })
                }
                Err(error) => {
                    let _ = reply(outbound, dispatch::envelope_failure(id, error.message())).await;
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.login",
                            actor: username,
                            user: "",
                            target: &device,
                            result: "denied",
                            code: error.message(),
                            source,
                        },
                    );
                    None
                }
            }
        }
        FirstFrame::Auth { id, token } => {
            let Ok(Some(session)) = auth.verify(token).await else {
                let _ = reply(
                    outbound,
                    dispatch::envelope_failure(id, auth_plane::SESSION_REFUSED),
                )
                .await;
                crate::audit::note(
                    data_dir,
                    crate::audit::Evidence {
                        event: "audit.login",
                        actor: "unknown",
                        user: "",
                        target: "",
                        result: "denied",
                        code: auth_plane::SESSION_REFUSED,
                        source,
                    },
                );
                return None;
            };
            let result = serde_json::to_value(AuthSuccess {
                authenticated: true,
            })
            .unwrap_or(Value::Null);
            reply(outbound, dispatch::envelope_success(id, result))
                .await
                .ok()?;
            // A stored-session presentation is routine admission - a
            // cookie, not evidence. The chain grows on the credential
            // sign-in and on denials; one row per connection would bury
            // both.
            let username = crate::auth::UserStore::new(data_dir)
                .username(&session.user_id)
                .unwrap_or_else(|_| session.user_id.clone());
            let device = crate::auth::SessionStore::new(data_dir)
                .device(&session.id)
                .unwrap_or_default();
            Some(RemoteIdentity {
                token: token.to_owned(),
                session,
                username,
                device,
            })
        }
        FirstFrame::Pair { id, .. } => {
            let _ = reply(
                outbound,
                dispatch::envelope_failure(
                    id,
                    "Pairing codes are not accepted. Sign in with: openbutler connect <host>:<port> <username>",
                ),
            )
            .await;
            None
        }
        FirstFrame::Refused { id } => {
            let _ = reply(
                outbound,
                dispatch::envelope_failure(id, auth_plane::REMOTE_FIRST_FRAME_REFUSED),
            )
            .await;
            None
        }
    }
}

/// Serialises one response frame and queues it for the writer task.
async fn reply(outbound: &Outbound, response: DaemonResponse) -> Result<(), ()> {
    let mut bytes = serde_json::to_vec(&response).map_err(|_| ())?;
    bytes.push(b'\n');
    outbound.send(bytes).await
}

/// Tears the write side down and waits for the writer to finish.
async fn drop_connection(outbound: Outbound, mut writer_task: tokio::task::JoinHandle<()>) {
    drop(outbound);
    if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::dispatch::fanout::EventSink;

    #[tokio::test]
    async fn attach_events_are_buffered_until_the_response_and_snapshot_are_sent() {
        let (tx, mut rx) = mpsc::channel(4);
        let (close, _closed) = watch::channel(false);
        let outbound = Outbound {
            tx,
            queued: Arc::new(AtomicUsize::new(0)),
            close,
            event_buffer: Arc::new(Mutex::new(EventBuffer::default())),
        };
        outbound.begin_event_buffer();
        assert!(outbound.try_send(b"patch-1".to_vec()));
        assert!(outbound.try_send(b"patch-2".to_vec()));
        assert!(
            rx.try_recv().is_err(),
            "events must not precede the response"
        );

        outbound.flush_event_buffer().await.unwrap();
        assert_eq!(
            rx.recv().await.map(|item| item.0),
            Some(b"patch-1".to_vec())
        );
        assert_eq!(
            rx.recv().await.map(|item| item.0),
            Some(b"patch-2".to_vec())
        );
        assert!(outbound.try_send(b"live".to_vec()));
        assert_eq!(rx.recv().await.map(|item| item.0), Some(b"live".to_vec()));
    }

    #[tokio::test]
    async fn output_overflow_marks_the_connection_for_close() {
        let (tx, _rx) = mpsc::channel(1);
        let (close, closed) = watch::channel(false);
        let outbound = Outbound {
            tx,
            queued: Arc::new(AtomicUsize::new(MAX_QUEUED_OUTPUT_BYTES - 1)),
            close,
            event_buffer: Arc::new(Mutex::new(EventBuffer::default())),
        };
        assert!(!outbound.try_send(vec![0; 2]));
        assert!(*closed.borrow());
    }
}
