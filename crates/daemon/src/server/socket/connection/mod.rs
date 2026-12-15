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

use openbutler_protocol::job::{
    EXECUTOR_HOSTED_CHANGED, EXECUTOR_SUBSCRIBE, HOST_CLOSED, HOST_DATA, HOST_OPENED, HostClosed,
    HostData, HostOpened, HostedServerInfo, JOB_OUTPUT, JOB_RESULT, JobOutput, JobResult,
};
use openbutler_protocol::payload::check_json_budget;
use openbutler_protocol::{FrameDecoder, MAX_ADMISSION_FRAME_BYTES, MAX_DAEMON_FRAME_BYTES};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

use crate::auth::AuthService;
use crate::dispatch::{self, Host};
use crate::executor::{OriginBinding, OriginHandle, SubscribeOutcome};

mod admission;
mod outbound;

use admission::{
    LeaseVerdict, admit, lease_verdict, negotiate_hello, next_frame, opens_with_admission,
    peek_hello,
};
use outbound::{ClientGuard, EventBuffer, Outbound, RosterGuard, reply};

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

    let mut negotiated_version = openbutler_protocol::DAEMON_PROTOCOL_VERSION;
    let mut negotiated_capabilities: Vec<String> = Vec::new();
    let mut negotiated_shell = String::new();
    let mut negotiated_sandbox = String::new();
    let auth = AuthService::new(data_dir.clone(), host.sign_in().clone());
    let mut remote_identity = None;
    if let Admission::Remote { auth_timeout } = admission {
        dispatch_state.set_remote(true);
        let admission = async {
            let mut frame = next_frame(
                &mut reader,
                &mut admission_decoder,
                &mut buffer,
                &mut pending,
            )
            .await?;
            // An executor may open with hello instead of auth: agree
            // the wire version first, then admit the frame after it
            // against the negotiated one. No hello means the legacy
            // default, exactly as before.
            let mut expected_version = openbutler_protocol::DAEMON_PROTOCOL_VERSION;
            let mut capabilities: Vec<String> = Vec::new();
            let mut outcome_shell = String::new();
            let mut outcome_sandbox = String::new();
            if peek_hello(&frame).is_some() {
                let outcome = negotiate_hello(&outbound, &frame).await?;
                expected_version = outcome.version;
                capabilities = outcome.capabilities;
                outcome_shell = outcome.shell;
                outcome_sandbox = outcome.sandbox;
                frame = next_frame(
                    &mut reader,
                    &mut admission_decoder,
                    &mut buffer,
                    &mut pending,
                )
                .await?;
            }
            admit(&auth, &frame, &outbound, &data_dir, "tcp", expected_version)
                .await
                .map(|identity| {
                    (
                        identity,
                        expected_version,
                        capabilities,
                        outcome_shell.clone(),
                        outcome_sandbox.clone(),
                    )
                })
        };
        let admitted = tokio::time::timeout(auth_timeout, admission)
            .await
            .unwrap_or(None);
        let (admitted_identity, version, capabilities, shell, sandbox) = match admitted {
            Some((identity, version, capabilities, shell, sandbox)) => {
                (Some(identity), version, capabilities, shell, sandbox)
            }
            None => (
                None,
                openbutler_protocol::DAEMON_PROTOCOL_VERSION,
                Vec::new(),
                String::new(),
                String::new(),
            ),
        };
        remote_identity = admitted_identity;
        negotiated_version = version;
        negotiated_capabilities = capabilities;
        negotiated_shell = shell;
        negotiated_sandbox = sandbox;
        if remote_identity.is_none() {
            return {
                drop(dispatch_state);
                // The roster's sink clone keeps the writer's channel open:
                // it must leave before the join or the join never returns.
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await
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
            drop_connection(
                outbound,
                writer_task,
                &mut reader,
                "connection ended",
                &host.logger(),
            )
            .await;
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
        if let Some(mut frame) = opening {
            // An executor may open with hello instead of admission:
            // negotiate first, then the frame after it is the opening
            // frame proper. A refused hello closes the door the same
            // way a refused admission does.
            let mut expected_version = openbutler_protocol::DAEMON_PROTOCOL_VERSION;
            let mut refused = false;
            while peek_hello(&frame).is_some() {
                match negotiate_hello(&outbound, &frame).await {
                    Some(outcome) => {
                        expected_version = outcome.version;
                        negotiated_version = outcome.version;
                        negotiated_capabilities = outcome.capabilities;
                        negotiated_shell = outcome.shell;
                        negotiated_sandbox = outcome.sandbox;
                    }
                    None => {
                        refused = true;
                        break;
                    }
                }
                match next_frame(&mut reader, &mut decoder, &mut buffer, &mut pending).await {
                    Some(next) => frame = next,
                    None => {
                        refused = true;
                        break;
                    }
                }
            }
            if refused {
                drop(dispatch_state);
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await;
                return;
            }
            if opens_with_admission(&frame) {
                let Some(identity) = admit(
                    &auth,
                    &frame,
                    &outbound,
                    &data_dir,
                    "pipe",
                    expected_version,
                )
                .await
                else {
                    // The refusal is already on the wire; the door
                    // closes the way the remote one does.
                    drop(dispatch_state);
                    drop(roster);
                    drop_connection(
                        outbound,
                        writer_task,
                        &mut reader,
                        "connection ended",
                        &host.logger(),
                    )
                    .await;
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
    // The session lease, from here on: an idle connection's identity
    // is re-verified on this tick too, not only when it next speaks —
    // a revoked or disabled account's connection ends within one
    // lease even while silent, instead of receiving live pushes
    // indefinitely. The executor pump below carries the same lease.
    // The interval is created here so the executor-door peek below
    // shares it: that peek awaits the first post-admission frame
    // and would otherwise park a revoked connection forever.
    let mut lease = tokio::time::interval(Duration::from_secs(30));
    lease.tick().await;
    let mut lease_strikes = 0u32;
    let first_frame = loop {
        tokio::select! {
            changed = close_rx.changed() => {
                if changed.is_err() || *close_rx.borrow() {
                    drop(dispatch_state);
                    drop(roster);
                    drop_connection(outbound, writer_task, &mut reader, "connection ended", &host.logger()).await;
                    return;
                }
            }
            _ = lease.tick() => {
                match lease_verdict(&auth, &remote_identity).await {
                    LeaseVerdict::Valid => lease_strikes = 0,
                    LeaseVerdict::Transient(error) => {
                        lease_strikes += 1;
                        host.logger().warn(
                            "connection.lease_transient",
                            serde_json::json!({"strikes": lease_strikes, "error": error}).as_object().cloned().unwrap_or_default(),
                        );
                        if lease_strikes >= 3 {
                            drop(dispatch_state);
                            drop(roster);
                            drop_connection(outbound, writer_task, &mut reader, "lease unreachable", &host.logger()).await;
                            return;
                        }
                    }
                    LeaseVerdict::Invalid => {
                        drop(dispatch_state);
                        drop(roster);
                        drop_connection(outbound, writer_task, &mut reader, "lease invalid", &host.logger()).await;
                        return;
                    }
                }
            }
            frame = next_frame(&mut reader, &mut decoder, &mut buffer, &mut pending) => break frame,
        }
    };
    if let Some(frame) = first_frame {
        let subscribed = serde_json::from_slice::<openbutler_protocol::DaemonRequest>(&frame)
            .ok()
            .filter(|request| {
                request.action == EXECUTOR_SUBSCRIBE && request.version == negotiated_version
            })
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
            let field = |key: &str| {
                request
                    .payload
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|value| {
                        !value.is_empty()
                            && value.chars().count() <= 64
                            && value.chars().all(|c| !c.is_control())
                    })
                    .map(str::to_owned)
            };
            let origin_label = field("originLabel");
            let origin_platform = field("originPlatform");
            // The origin's locally defined hosted servers (origin-
            // scope MCP): ids and transports only, leniently parsed
            // and filtered to the id alphabet the daemon itself
            // accepts — anything else simply does not host.
            let hosted_servers: Vec<HostedServerInfo> = request
                .payload
                .get("hostedServers")
                .map(|value| {
                    serde_json::from_value::<Vec<HostedServerInfo>>(value.clone())
                        .unwrap_or_default()
                })
                .unwrap_or_default()
                .into_iter()
                .filter(|server| {
                    !server.id.is_empty()
                        && server.id.len() <= 59
                        && server
                            .id
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                })
                .collect();
            let (enrolled_credential, claim_refusal) = match origin_store.claim_with_fields(
                &origin,
                &claim_account,
                presented,
                origin_label.as_deref(),
                origin_platform.as_deref(),
            ) {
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
                let _ = reply(
                    &outbound,
                    dispatch::envelope_failure_at(&request.id, negotiated_version, sentence),
                )
                .await;
                drop(dispatch_state);
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await;
                return;
            }
            // The ack rides the same envelope every door uses; computed
            // before the subscribe so a serialization failure (which
            // cannot happen for a Value payload) leaves no slot behind
            // (and a just-minted enrollment is rolled back below).
            let ack_payload =
                serde_json::to_value(openbutler_protocol::job::ExecutorSubscribeAck {
                    subscribed: true,
                    capabilities: negotiated_capabilities.clone(),
                    sandbox: negotiated_sandbox.clone(),
                    origin_credential: enrolled_credential.clone(),
                })
                .unwrap_or(serde_json::Value::Null);
            let ack = serde_json::to_vec(&dispatch::envelope_success_at(
                &request.id,
                negotiated_version,
                ack_payload,
            ))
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
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await;
                return;
            };
            let outcome = host.origin_registry().subscribe(
                &origin,
                OriginHandle {
                    to_origin: tx,
                    pending: pending_jobs.clone(),
                    outputs: output_jobs.clone(),
                    shell: negotiated_shell.clone(),
                    platform: origin_platform.clone().unwrap_or_default(),
                    sandbox: negotiated_sandbox.clone(),
                    hosted_servers,
                },
                binding,
            );
            if outcome == SubscribeOutcome::Refused {
                if enrolled_credential.is_some() {
                    let _ = origin_store.revoke(&origin, &claim_account);
                }
                let _ = reply(
                    &outbound,
                    dispatch::envelope_failure_at(
                        &request.id,
                        negotiated_version,
                        "That origin is already claimed by another account.",
                    ),
                )
                .await;
                drop(dispatch_state);
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await;
                return;
            }
            if outbound.send_confirmed(ack).await.is_err() {
                host.origin_registry()
                    .drop_origin_if_current(&origin, &mine);
                if enrolled_credential.is_some() {
                    let _ = origin_store.revoke(&origin, &claim_account);
                }
                drop(dispatch_state);
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await;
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
            let mut lease_strikes = 0u32;
            let mut pump_end_reason = "connection ended";
            loop {
                tokio::select! {
                    changed = close_rx.changed() => {
                        if changed.is_err() || *close_rx.borrow() {
                            break;
                        }
                    }
                    _ = lease.tick() => {
                        match lease_verdict(&auth, &remote_identity).await {
                            LeaseVerdict::Valid => lease_strikes = 0,
                            LeaseVerdict::Transient(error) => {
                                lease_strikes += 1;
                                host.logger().warn(
                                    "connection.lease_transient",
                                    serde_json::json!({"strikes": lease_strikes, "error": error}).as_object().cloned().unwrap_or_default(),
                                );
                                if lease_strikes >= 3 {
                                    pump_end_reason = "lease unreachable";
                                    break;
                                }
                            }
                            LeaseVerdict::Invalid => {
                                pump_end_reason = "lease invalid";
                                break;
                            }
                        }
                    }
                    frame = next_frame(&mut reader, &mut decoder, &mut buffer, &mut pending) => {
                        let Some(frame) = frame else { break };
                        match lease_verdict(&auth, &remote_identity).await {
                            LeaseVerdict::Valid => lease_strikes = 0,
                            LeaseVerdict::Transient(error) => {
                                lease_strikes += 1;
                                host.logger().warn(
                                    "connection.lease_transient",
                                    serde_json::json!({"strikes": lease_strikes, "error": error}).as_object().cloned().unwrap_or_default(),
                                );
                                if lease_strikes >= 3 {
                                    pump_end_reason = "lease unreachable";
                                    break;
                                }
                            }
                            LeaseVerdict::Invalid => {
                                pump_end_reason = "lease invalid";
                                break;
                            }
                        }
                        // Only job frames belong to the pump; anything
                        // else is not this connection's business.
                        if let Ok(request) = serde_json::from_slice::<openbutler_protocol::DaemonRequest>(&frame) {
                            if request.version != negotiated_version {
                                continue;
                            }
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
                                HOST_OPENED => {
                                    if let Ok(opened) = serde_json::from_value::<HostOpened>(Value::Object(request.payload)) {
                                        crate::executor::relay::hub().complete_opened(
                                            &opened.session_id,
                                            opened.ok,
                                            opened.error,
                                            opened.boundary,
                                        );
                                    }
                                }
                                HOST_DATA => {
                                    if let Ok(data) = serde_json::from_value::<HostData>(Value::Object(request.payload)) {
                                        crate::executor::relay::hub()
                                            .forward_to_sidecar(&data.session_id, &data.data_base64)
                                            .await;
                                    }
                                }
                                HOST_CLOSED => {
                                    if let Ok(closed) = serde_json::from_value::<HostClosed>(Value::Object(request.payload)) {
                                        crate::executor::relay::hub()
                                            .forward_closed(&closed.session_id, closed.error)
                                            .await;
                                    }
                                }
                                EXECUTOR_HOSTED_CHANGED => {
                                    // The origin's definition file changed
                                    // mid-subscription: replace its
                                    // reported list in place (same lenient
                                    // parse and id filter as subscribe).
                                    // Running sessions keep their set;
                                    // the next turn reads the new list.
                                    let servers: Vec<HostedServerInfo> = request
                                        .payload
                                        .get("hostedServers")
                                        .map(|value| {
                                            serde_json::from_value::<Vec<HostedServerInfo>>(
                                                value.clone(),
                                            )
                                            .unwrap_or_default()
                                        })
                                        .unwrap_or_default()
                                        .into_iter()
                                        .filter(|server| {
                                            !server.id.is_empty()
                                                && server.id.len() <= 59
                                                && server.id.chars().all(|c| {
                                                    c.is_ascii_alphanumeric() || c == '_' || c == '-'
                                                })
                                        })
                                        .collect();
                                    host.origin_registry().update_hosted(&origin, servers);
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
            host.origin_registry()
                .drop_origin_if_current(&origin, &mine);
            // Hosted relay sessions die with their origin: transports
            // close and openers fail instead of hanging.
            crate::executor::relay::hub().close_origin(&origin).await;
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

            drop(dispatch_state);
            drop(roster);
            drop_connection(
                outbound,
                writer_task,
                &mut reader,
                pump_end_reason,
                &host.logger(),
            )
            .await;
            return;
        }
        pending.push_front(frame);
    }

    // The lease created above the executor-door peek guards this loop too.
    let mut lease_strikes = 0u32;
    let mut main_end_reason = "connection ended";
    loop {
        let frame = tokio::select! {
            _ = close_rx.changed() => {
                if *close_rx.borrow() {
                    break;
                }
                continue;
            }
            _ = lease.tick() => {
                match lease_verdict(&auth, &remote_identity).await {
                    LeaseVerdict::Valid => lease_strikes = 0,
                    LeaseVerdict::Transient(error) => {
                        lease_strikes += 1;
                        host.logger().warn(
                            "connection.lease_transient",
                            serde_json::json!({"strikes": lease_strikes, "error": error}).as_object().cloned().unwrap_or_default(),
                        );
                        if lease_strikes >= 3 {
                            main_end_reason = "lease unreachable";
                            break;
                        }
                    }
                    LeaseVerdict::Invalid => {
                        main_end_reason = "lease invalid";
                        break;
                    }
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
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await
            };
        }
        let Ok(request) = serde_json::from_slice::<openbutler_protocol::DaemonRequest>(&frame)
        else {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await
            };
        };
        match lease_verdict(&auth, &remote_identity).await {
            LeaseVerdict::Valid => lease_strikes = 0,
            LeaseVerdict::Transient(error) => {
                lease_strikes += 1;
                host.logger().warn(
                    "connection.lease_transient",
                    serde_json::json!({"strikes": lease_strikes, "error": error})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                if lease_strikes >= 3 {
                    main_end_reason = "lease unreachable";
                    break;
                }
            }
            LeaseVerdict::Invalid => {
                main_end_reason = "lease invalid";
                break;
            }
        }
        let buffer_events = request.action == "attach";
        if buffer_events {
            outbound.begin_event_buffer();
        }
        // Dispatch is synchronous and can block on stores, disks and
        // subprocesses, so it runs on the blocking pool under the
        // doors' shared deadline (`server::DISPATCH_TIMEOUT`) instead
        // of parking this async connection task. The per-connection
        // state moves into the closure and comes back with the
        // answer; `mem::take` leaves an empty placeholder behind, so
        // the timeout path compiles and drops harmlessly while the
        // detached thread still owns the real state.
        let request_id = request.id.clone();
        let state_for_dispatch = std::mem::take(&mut dispatch_state);
        let host_for_dispatch = host.clone();
        let data_dir_for_dispatch = data_dir.clone();
        let dispatched = tokio::time::timeout(
            crate::server::DISPATCH_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let mut state = state_for_dispatch;
                let response = dispatch::handle(
                    &host_for_dispatch,
                    &data_dir_for_dispatch,
                    &mut state,
                    &request,
                );
                (response, state)
            }),
        )
        .await;
        let mut close_after_response = false;
        let response = match dispatched {
            Ok(Ok((response, returned_state))) => {
                dispatch_state = returned_state;
                response
            }
            Ok(Err(join_error)) => {
                close_after_response = true;
                host.logger().error(
                    "connection.dispatch_panicked",
                    serde_json::json!({"error": join_error.to_string()})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                dispatch::envelope_failure(&request_id, "The host could not answer that request.")
            }
            Err(_elapsed) => {
                close_after_response = true;
                dispatch::envelope_failure(&request_id, crate::server::DISPATCH_TIMEOUT_SENTENCE)
            }
        };
        let Ok(mut bytes) = serde_json::to_vec(&response) else {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await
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
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await
            };
        }
        // A timed-out or panicked dispatch still owns the real state
        // (or lost it): the failure answer is on the wire, now close.
        if close_after_response {
            break;
        }
        // Events an action queued behind its answer (the attach snapshot
        // event) go out only after the response is on the wire.
        for frame in dispatch_state.take_pending_events() {
            if outbound.send(frame).await.is_err() {
                return {
                    drop(dispatch_state);
                    drop(roster);
                    drop_connection(
                        outbound,
                        writer_task,
                        &mut reader,
                        "connection ended",
                        &host.logger(),
                    )
                    .await
                };
            }
        }
        if buffer_events && outbound.flush_event_buffer().await.is_err() {
            return {
                drop(dispatch_state);
                drop(roster);
                drop_connection(
                    outbound,
                    writer_task,
                    &mut reader,
                    "connection ended",
                    &host.logger(),
                )
                .await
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
    drop_connection(
        outbound,
        writer_task,
        &mut reader,
        main_end_reason,
        &host.logger(),
    )
    .await;
}

/// Tears the write side down and waits for the writer to finish.
async fn drop_connection<R: AsyncRead + Unpin>(
    outbound: Outbound,
    mut writer_task: tokio::task::JoinHandle<()>,
    reader: &mut R,
    reason: &str,
    logger: &crate::logging::Logger,
) {
    logger.error(
        "connection.dropped",
        serde_json::json!({"reason": reason})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    drop(outbound);
    if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }
    // Drain whatever the peer already sent before the socket drops:
    // closing with unread received data turns the FIN into a RST and
    // discards frames the peer has not read on its side yet.
    let mut buf = [0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await;
}
