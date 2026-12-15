//! Admission: the opening frame, the verified identity, revalidation.

use std::collections::VecDeque;
use std::path::Path;

use openbutler_protocol::auth::{self as auth_plane, FirstFrame};
use openbutler_protocol::job::{EXECUTOR_HELLO, HelloRequest, select_common_version};
use openbutler_protocol::{DaemonRequest, FrameDecoder};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::MAX_FRAMES_PER_READ;
use super::outbound::{Outbound, reply};
use crate::auth::{AuthService, ClientSession};
use crate::dispatch;

pub(super) struct RemoteIdentity {
    pub(super) token: String,
    pub(super) session: ClientSession,
    /// The display identity admission resolved: the account's username
    /// (raw user id when the lookup fails) and the device label.
    pub(super) username: String,
    pub(super) device: String,
}

/// Yields the next complete frame, reading until the decoder has one.
/// `None` means EOF or a breached frame cap — the caller closes.
pub(super) async fn next_frame<R>(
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
pub(super) fn opens_with_admission(frame: &[u8]) -> bool {
    auth_plane::parse_admission_frame(frame).is_some_and(|parsed| {
        matches!(
            parsed.classify(),
            FirstFrame::Login { .. } | FirstFrame::Auth { .. }
        )
    })
}

/// Whether this frame opens an executor hello negotiation: the one
/// frame the door reads without the strict envelope version gate,
/// because agreeing that version is its whole job. Lenient by
/// design — a hello from a future executor must parse here or the
/// refusal sentence can never be reached.
pub(super) fn peek_hello(frame: &[u8]) -> Option<(String, HelloRequest)> {
    let request: DaemonRequest = serde_json::from_slice(frame).ok()?;
    if request.action != EXECUTOR_HELLO {
        return None;
    }
    let DaemonRequest { id, payload, .. } = request;
    let hello: HelloRequest = serde_json::from_value(Value::Object(payload)).ok()?;
    Some((id, hello))
}

/// One successful negotiation: the wire version both sides speak
/// for this connection, and the capabilities the executor declared.
pub(super) struct HelloOutcome {
    pub(super) version: u32,
    pub(super) capabilities: Vec<String>,
    /// The shell dialect the executor declared (`powershell` / `cmd` /
    /// `posix`); the daemon generates commands in it.
    pub(super) shell: String,
    /// The sandbox boundary the executor's runs execute under
    /// (`bwrap` / `seatbelt` / `mxc` / `none`), as declared.
    pub(super) sandbox: String,
}

/// Answers one hello: the chosen common version on success, the
/// direction-named refusal sentence when no version overlaps —
/// the executor is told to update itself only when it is the stale
/// side. `None` means the connection closes without admission.
pub(super) async fn negotiate_hello(outbound: &Outbound, frame: &[u8]) -> Option<HelloOutcome> {
    let (id, hello) = peek_hello(frame)?;
    let chosen = select_common_version(
        hello.protocol_min,
        hello.protocol_max,
        crate::executor::PROTOCOL_MIN,
        crate::executor::PROTOCOL_MAX,
    );
    match chosen {
        Some(version) => {
            reply(
                outbound,
                dispatch::envelope_success_at(
                    &id,
                    version,
                    serde_json::json!({ "chosenVersion": version }),
                ),
            )
            .await
            .ok()?;
            Some(HelloOutcome {
                version,
                capabilities: hello.capabilities,
                shell: hello.shell,
                sandbox: hello.sandbox,
            })
        }
        None => {
            let sentence = if hello.protocol_min > crate::executor::PROTOCOL_MAX {
                crate::executor::HELLO_REFUSED_DAEMON_STALE
            } else {
                crate::executor::HELLO_REFUSED_EXECUTOR_STALE
            };
            let _ = reply(
                outbound,
                dispatch::envelope_failure_at(&id, crate::executor::PROTOCOL_MAX, sentence),
            )
            .await;
            None
        }
    }
}

/// Whether a pump's admission session still verifies — the main loop's
/// per-frame check, reused at the pump's lease ticks and inbound job
/// frames. A machine-local subscription (no signed-in identity) holds
/// no session and needs none.
/// The lease re-verification verdict: a session that is
/// DEFINITELY gone (unknown token, id mismatch, disabled
/// account) ends the connection; a transient store error does
/// not — the caller logs it, counts strikes, and only drops
/// after repeated failure. (Treating any verify error as
/// invalid dropped live clients mid-turn under write load.)
pub(super) enum LeaseVerdict {
    Valid,
    Invalid,
    Transient(String),
}

pub(super) async fn lease_verdict(
    auth: &AuthService,
    identity: &Option<RemoteIdentity>,
) -> LeaseVerdict {
    let Some(identity) = identity else {
        return LeaseVerdict::Valid;
    };
    match auth.verify(&identity.token).await {
        Ok(Some(current)) if current.id == identity.session.id => LeaseVerdict::Valid,
        Ok(_) => LeaseVerdict::Invalid,
        Err(error) => LeaseVerdict::Transient(error.to_string()),
    }
}

/// The admission verdict for one opening frame: answer with the fixed
/// wording and retain the verified identity for per-request revalidation.
/// `source` names the door in the audit chain (`tcp` / `pipe`).
pub(super) async fn admit(
    auth: &AuthService,
    frame: &[u8],
    outbound: &Outbound,
    data_dir: &Path,
    source: &str,
    expected_version: u32,
) -> Option<RemoteIdentity> {
    use crate::auth::admission::{AdmissionOutcome, evaluate_admission};

    match evaluate_admission(auth, frame, data_dir, source, expected_version, true, None).await {
        AdmissionOutcome::Admitted {
            id,
            payload,
            session,
            token,
            login_username,
            device_label,
            ..
        } => {
            reply(
                outbound,
                dispatch::envelope_success_at(&id, expected_version, payload),
            )
            .await
            .ok()?;
            // Login carries the presented username and device label;
            // a stored-session auth resolves both from the stores.
            // No audit row for the auth case: a routine admission is
            // a cookie, not evidence (see `evaluate_admission`).
            let username = match login_username {
                Some(username) => username,
                None => crate::auth::UserStore::new(data_dir)
                    .username(&session.user_id)
                    .unwrap_or_else(|_| session.user_id.clone()),
            };
            let device = if device_label.is_empty() {
                crate::auth::SessionStore::new(data_dir)
                    .device(&session.id)
                    .unwrap_or_default()
            } else {
                device_label
            };
            Some(RemoteIdentity {
                token,
                session,
                username,
                device,
            })
        }
        // Over-budget closes silently on this door: no parse, no
        // refusal frame (the control plane nacks instead).
        AdmissionOutcome::OverBudget => None,
        AdmissionOutcome::Pair { id } => {
            let _ = reply(
                outbound,
                dispatch::envelope_failure_at(
                    &id,
                    expected_version,
                    "Pairing codes are not accepted. Sign in with: openbutler connect <host>:<port> <username>",
                ),
            )
            .await;
            None
        }
        AdmissionOutcome::Refused { id, sentence } => {
            let _ = reply(
                outbound,
                dispatch::envelope_failure_at(&id, expected_version, &sentence),
            )
            .await;
            None
        }
    }
}
