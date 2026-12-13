//! Connection admission: the opening frame, identity, and the loop.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use openbutler_protocol::auth::{self as auth_plane, AuthSuccess, FirstFrame, LoginSuccess};
use openbutler_protocol::{DaemonRequest, DaemonResponse, FrameDecoder, MAX_DAEMON_FRAME_BYTES};
use serde_json::Value;

use super::frame_io::{read_ws_frame, send_frame};
use crate::auth::{AuthService, ClientSession};
use crate::dispatch::{self, DispatchState, Host};

/// The machine credential file: the control plane's own secret,
/// readable only by this machine's user (the data directory is
/// user-owned), presented by same-machine clients instead of a
/// session token. Loopback TCP proves nothing about the OS user —
/// any local process (or browser code that can dial loopback) can
/// connect — so the peer address alone never mints the machine
/// identity; possession of this file does, the same boundary the
/// 0600 host pipe carries.
pub(crate) fn plane_token_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("control-plane.token")
}

/// The machine credential, read back: `None` when no plane has
/// generated one yet (clients then fall back to a named session).
pub(crate) fn read_plane_token(data_dir: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(plane_token_path(data_dir)).ok()?;
    let token = text.trim().to_owned();
    (!token.is_empty()).then_some(token)
}

/// Load-or-generate the machine credential. Generation is exclusive
/// (`create_new`): a racing plane instance reads back the winner's
/// token instead of overwriting it. A failure leaves the plane
/// serving named logins only — the loopback machine arm stays shut.
pub(crate) fn ensure_plane_token(data_dir: &std::path::Path) -> Option<String> {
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

/// One admitted connection: the WebSocket handshake first (the client
/// dials `ws://`, exactly as it does for the host's own door), then the
/// same first-frame rules and only the lifecycle actions.
pub(super) async fn handle_connection(
    stream: tokio::net::TcpStream,
    host: Arc<Host>,
    data_dir: PathBuf,
    loopback: bool,
    plane_token: Option<&str>,
) -> Result<(), ()> {
    let mut ws = tokio_tungstenite::accept_async(stream)
        .await
        .map_err(|_| ())?;
    let mut decoder = FrameDecoder::new(MAX_DAEMON_FRAME_BYTES);
    let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
    let auth = AuthService::new(data_dir.clone(), host.sign_in().clone());

    // Admission: the opening frame is login or auth, exactly as on the
    // host's door - this plane never accepts a frame before identity.
    let admitted = match tokio::time::timeout(
        crate::auth::REMOTE_AUTH_TIMEOUT,
        read_ws_frame(&mut ws, &mut decoder, &mut pending),
    )
    .await
    {
        Ok(Some(frame)) => admit(&auth, &frame, &data_dir, loopback, plane_token).await,
        _ => Admitted::Denied {
            nack: dispatch::envelope_failure("", auth_plane::REMOTE_FIRST_FRAME_REFUSED),
        },
    };
    let (identity, ack) = match admitted {
        Admitted::Ok { identity, ack } => (identity, ack),
        Admitted::Denied { nack } => {
            let _ = send_frame(&mut ws, &nack).await;
            return Ok(());
        }
    };
    if send_frame(&mut ws, &ack).await.is_err() {
        return Ok(());
    }

    // The gate rides the connection: the account's role and keys, empty
    // on store failure so the gate denies by default.
    let mut state = DispatchState::new();
    // The door is marked, never trusted by itself: loopback peers
    // arrive not-remote, remote peers ride the account their token
    // admitted. Which identity the keys below grant is decided by
    // who signed in, not by where the socket came from.
    state.set_remote(!loopback);
    state.set_actor(identity.session.id.clone());
    state.set_user(identity.session.user_id.clone());
    // Only the plane-token knock carries the machine identity. A
    // named login on loopback rides its own account's keys like any
    // other door — the loopback address is not an administrator —
    // and a legacy session with an empty user id is an ordinary
    // identity with no keys at all, never the machine marker.
    if identity.machine {
        state.trust_machine_identity();
    } else if let Ok((role, capabilities)) =
        crate::auth::UserStore::new(&data_dir).role_and_capabilities(&identity.session.user_id)
    {
        state.set_role(&role);
        state.set_capabilities(capabilities);
    }

    loop {
        let Some(frame) = read_ws_frame(&mut ws, &mut decoder, &mut pending).await else {
            break;
        };
        // Revalidate the session per request, the way the host's door
        // does - only the plane-token machine marker has no session
        // to revalidate (a legacy empty-user session revalidates
        // like any other).
        if !identity.machine {
            match auth.verify(&identity.token).await {
                Ok(Some(current)) if current.id == identity.session.id => {}
                _ => break,
            }
        }
        // The framed doors' JSON budget before parsing, every frame:
        // the admission frame already paid it; later frames on this
        // loop did not. Over-budget closes the connection like the
        // framed door's oversized read.
        if openbutler_protocol::payload::check_json_budget(&frame).is_err() {
            break;
        }
        let Ok(request) = serde_json::from_slice::<DaemonRequest>(&frame) else {
            let _ = send_frame(
                &mut ws,
                &dispatch::envelope_failure("", "The frame is not a request."),
            )
            .await;
            continue;
        };
        let id = request.id.clone();
        let response = match super::lifecycle::lifecycle(&mut state, &data_dir, &request).await {
            Ok(payload) => dispatch::envelope_success(&id, payload),
            Err(message) => dispatch::envelope_failure(&id, &message),
        };
        if send_frame(&mut ws, &response).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// The admission verdict: either an identity plus its acknowledgment, or
/// the refusal frame the opening earned.
pub(super) enum Admitted {
    Ok {
        identity: Identity,
        ack: DaemonResponse,
    },
    Denied {
        nack: DaemonResponse,
    },
}

/// The admission verdict, mirroring the host's door: login trades the
/// password, auth presents the stored token. Sign-ins and refusals land
/// on the chain exactly as they do on the host's door - the plane is a
/// door, and a door that does not record who knocked is half a door.
pub(super) async fn admit(
    auth: &AuthService,
    frame: &[u8],
    data_dir: &std::path::Path,
    loopback: bool,
    plane_token: Option<&str>,
) -> Admitted {
    if openbutler_protocol::payload::check_json_budget(frame).is_err() {
        return Admitted::Denied {
            nack: dispatch::envelope_failure("", auth_plane::REMOTE_FIRST_FRAME_REFUSED),
        };
    }
    let Some(parsed) = auth_plane::parse_admission_frame(frame) else {
        return Admitted::Denied {
            nack: dispatch::envelope_failure("", auth_plane::REMOTE_FIRST_FRAME_REFUSED),
        };
    };
    match parsed.classify() {
        FirstFrame::Login {
            id,
            username,
            password,
        } => {
            let device = parsed.device_label();
            match auth.login(username, password, &device).await {
                Ok(issued) => {
                    let payload = serde_json::to_value(LoginSuccess {
                        device_id: issued.id.clone(),
                        token: issued.token.clone(),
                        expires_at: crate::store::device_sessions::expires_at_iso(&issued),
                    })
                    .unwrap_or(Value::Null);
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.login",
                            actor: &issued.id,
                            user: &issued.user_id,
                            target: &device,
                            result: "ok",
                            code: "",
                            source: "tcp",
                        },
                    );
                    Admitted::Ok {
                        identity: Identity {
                            token: issued.token,
                            machine: false,
                            session: ClientSession {
                                id: issued.id,
                                user_id: issued.user_id,
                                expires_at_ms: issued.expires_at_ms,
                            },
                        },
                        ack: dispatch::envelope_success(id, payload),
                    }
                }
                Err(error) => {
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.login",
                            actor: username,
                            user: "",
                            target: &device,
                            result: "denied",
                            code: error.message(),
                            source: "tcp",
                        },
                    );
                    Admitted::Denied {
                        nack: dispatch::envelope_failure(id, error.message()),
                    }
                }
            }
        }
        FirstFrame::Auth { id, token }
            if loopback
                && plane_token.is_some_and(|expected| {
                    crate::auth::ct_eq(token.as_bytes(), expected.as_bytes())
                }) =>
        {
            // The machine credential proved itself: possession of the
            // user-owned token file is the identity. Any other token
            // on loopback falls through to ordinary session
            // verification below — the peer address alone mints
            // nothing.
            Admitted::Ok {
                identity: Identity {
                    token: String::new(),
                    machine: true,
                    session: ClientSession {
                        id: "local".to_owned(),
                        user_id: String::new(),
                        expires_at_ms: u64::MAX,
                    },
                },
                ack: dispatch::envelope_success(
                    id,
                    serde_json::to_value(AuthSuccess {
                        authenticated: true,
                    })
                    .unwrap_or(Value::Null),
                ),
            }
        }
        FirstFrame::Auth { id, token } => {
            let Ok(Some(session)) = auth.verify(token).await else {
                crate::audit::note(
                    data_dir,
                    crate::audit::Evidence {
                        event: "audit.login",
                        actor: "unknown",
                        user: "",
                        target: "",
                        result: "denied",
                        code: auth_plane::SESSION_REFUSED,
                        source: "tcp",
                    },
                );
                return Admitted::Denied {
                    nack: dispatch::envelope_failure(id, auth_plane::SESSION_REFUSED),
                };
            };
            let payload = serde_json::to_value(AuthSuccess {
                authenticated: true,
            })
            .unwrap_or(Value::Null);
            Admitted::Ok {
                identity: Identity {
                    token: token.to_owned(),
                    machine: false,
                    session,
                },
                ack: dispatch::envelope_success(id, payload),
            }
        }
        FirstFrame::Pair { id, .. } | FirstFrame::Refused { id } => Admitted::Denied {
            nack: dispatch::envelope_failure(id, auth_plane::REMOTE_FIRST_FRAME_REFUSED),
        },
    }
}

/// One admitted client. `machine` is set only by the plane-token
/// arm: a verified session with an empty `user_id` (legacy rows)
/// is an ordinary identity with no account keys, never the
/// machine marker.
pub(super) struct Identity {
    pub(super) token: String,
    pub(super) machine: bool,
    pub(super) session: ClientSession,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::path::PathBuf::from("/tmp").join(format!(
            "ob-supervisor-adm-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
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

    /// Regression (security hunt): a legacy device session row with
    /// an empty `user_id` (pre-account installs) must not be
    /// promoted to the machine identity on this plane. Only the
    /// plane-token knock carries the machine marker; a verified
    /// legacy session rides its (empty) account keys like any
    /// other named identity — which is to say, none — and the
    /// host.manage gate refuses it.
    #[tokio::test]
    async fn a_legacy_empty_user_session_is_not_the_machine() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let dir = temp_data_dir("legacy-empty");
        let sessions = crate::auth::SessionStore::new(&dir);
        let now = chrono::Utc::now().timestamp_millis() as u64;
        let legacy = sessions
            .mint("", "legacy-device", now)
            .expect("a legacy session row mints with an empty user");

        let (listener, bound) = super::super::bind_plane(0).await.expect("bind");
        let served = tokio::spawn(super::super::serve_listener(listener, dir.clone()));
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{bound}"))
            .await
            .expect("handshake");
        let auth_frame = format!(
            "{{\"version\":2,\"id\":\"x\",\"action\":\"auth\",\"token\":\"{}\"}}\n",
            legacy.token
        );
        ws.send(Message::Text(auth_frame.into()))
            .await
            .expect("auth frame");
        let ack = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next())
            .await
            .expect("ack in time")
            .expect("ack frame")
            .expect("ack ok");
        assert!(
            ack.to_string().contains("\"authenticated\":true"),
            "the legacy session itself verifies: {ack:?}"
        );

        let status = DaemonRequest::new("s1", "status");
        ws.send(Message::Text(
            format!("{}\n", serde_json::to_string(&status).unwrap()).into(),
        ))
        .await
        .expect("status frame");
        let answer = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next())
            .await
            .expect("answer in time")
            .expect("answer frame")
            .expect("answer ok")
            .to_string();
        assert!(
            answer.contains("Permission denied"),
            "a legacy empty-user session is not the machine: {answer}"
        );
        served.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
