//! Admission: the opening frame, the verified identity, revalidation.

use std::collections::VecDeque;
use std::path::Path;

use openbutler_protocol::FrameDecoder;
use openbutler_protocol::auth::{self as auth_plane, AuthSuccess, FirstFrame, LoginSuccess};
use openbutler_protocol::payload::check_json_budget;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::MAX_FRAMES_PER_READ;
use super::outbound::{Outbound, reply};
use crate::auth::{AuthService, ClientSession};
use crate::dispatch;
use crate::store::device_sessions::expires_at_iso;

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

/// Whether a pump's admission session still verifies — the main loop's
/// per-frame check, reused at the pump's lease ticks and inbound job
/// frames. A machine-local subscription (no signed-in identity) holds
/// no session and needs none.
pub(super) async fn pump_session_valid(
    auth: &AuthService,
    identity: &Option<RemoteIdentity>,
) -> bool {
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
pub(super) async fn admit(
    auth: &AuthService,
    frame: &[u8],
    outbound: &Outbound,
    data_dir: &Path,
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
