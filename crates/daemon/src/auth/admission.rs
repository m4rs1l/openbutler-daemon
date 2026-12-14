//! The one opening-frame evaluation every admission door runs.
//!
//! The framed host door and the supervisor control plane both open
//! with a `login` or `auth` frame, both pay the JSON budget first,
//! both record the same audit rows, and both answer the same fixed
//! sentences. What differs is door-local: the negotiated wire
//! version a reply is stamped with, the host door's strict version
//! pre-check, the supervisor's loopback machine credential, and how
//! the admitted identity is dressed afterwards. This module owns
//! the shared evaluation; each door maps the outcome onto its own
//! wire.

use std::path::Path;

use openbutler_protocol::DaemonRequest;
use openbutler_protocol::auth::{self as auth_plane, AuthSuccess, LoginSuccess};
use openbutler_protocol::payload::check_json_budget;
use serde_json::Value;

use super::{AuthService, ClientSession};

/// The loopback machine credential, for doors that carry one: a
/// presented token equal to this expected secret admits as the
/// machine identity instead of a named session. Only the caller
/// decides whether the peer may present it at all (loopback).
#[derive(Clone, Copy)]
pub(crate) struct MachineAdmission<'a> {
    pub(crate) expected_token: &'a str,
}

/// One opening frame, evaluated.
#[derive(Debug)]
pub(crate) enum AdmissionOutcome {
    /// Admitted: the success payload to answer with, the session it
    /// resolved to, and — login only — who presented which label.
    Admitted {
        id: String,
        payload: Value,
        session: ClientSession,
        token: String,
        machine: bool,
        login_username: Option<String>,
        device_label: String,
    },
    /// A legacy pairing frame: each door speaks its own refusal for
    /// it (the host door names the removed command, the control
    /// plane answers the generic first-frame sentence).
    Pair { id: String },
    /// The frame breached the JSON budget before any parse. Doors
    /// answer this differently by design — the host door closes
    /// silently, the control plane nacks — so it stays its own
    /// outcome instead of collapsing into `Refused`.
    OverBudget,
    /// Refused with this exact sentence; `id` is the correlation id
    /// to answer under (empty when the frame never parsed).
    Refused { id: String, sentence: String },
}

fn refused(id: &str) -> AdmissionOutcome {
    AdmissionOutcome::Refused {
        id: id.to_owned(),
        sentence: auth_plane::REMOTE_FIRST_FRAME_REFUSED.to_owned(),
    }
}

/// Evaluates one admission frame against `expected_version`.
///
/// `strict_version_precheck` is the host door's rule: a frame
/// stamped with another version is refused with an empty id before
/// classification, because on that door the version may have been
/// negotiated by hello and the frame's own id is not trusted yet.
/// `source` names the door in the audit chain (`tcp` / `pipe`).
pub(crate) async fn evaluate_admission(
    auth: &AuthService,
    frame: &[u8],
    data_dir: &Path,
    source: &str,
    expected_version: u32,
    strict_version_precheck: bool,
    machine: Option<MachineAdmission<'_>>,
) -> AdmissionOutcome {
    if check_json_budget(frame).is_err() {
        return AdmissionOutcome::OverBudget;
    }
    if strict_version_precheck {
        let version_ok = serde_json::from_slice::<DaemonRequest>(frame)
            .map(|request| request.version == expected_version)
            .unwrap_or(false);
        if !version_ok {
            return refused("");
        }
    }
    let Some(parsed) = auth_plane::parse_admission_frame(frame) else {
        return refused("");
    };
    match parsed.classify_with_version(expected_version) {
        auth_plane::FirstFrame::Login {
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
                            source,
                        },
                    );
                    AdmissionOutcome::Admitted {
                        id: id.to_owned(),
                        payload,
                        session: ClientSession {
                            id: issued.id,
                            user_id: issued.user_id,
                            expires_at_ms: issued.expires_at_ms,
                        },
                        token: issued.token,
                        machine: false,
                        login_username: Some(username.to_owned()),
                        device_label: device,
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
                            source,
                        },
                    );
                    AdmissionOutcome::Refused {
                        id: id.to_owned(),
                        sentence: error.message().to_owned(),
                    }
                }
            }
        }
        auth_plane::FirstFrame::Auth { id, token }
            if machine.is_some_and(|machine| {
                crate::auth::ct_eq(token.as_bytes(), machine.expected_token.as_bytes())
            }) =>
        {
            // The machine credential proved itself: possession of the
            // user-owned token file is the identity. No audit row —
            // the knock is routine, like a stored-session auth.
            AdmissionOutcome::Admitted {
                id: id.to_owned(),
                payload: serde_json::to_value(AuthSuccess {
                    authenticated: true,
                })
                .unwrap_or(Value::Null),
                session: ClientSession {
                    id: "local".to_owned(),
                    user_id: String::new(),
                    expires_at_ms: u64::MAX,
                },
                token: String::new(),
                machine: true,
                login_username: None,
                device_label: String::new(),
            }
        }
        auth_plane::FirstFrame::Auth { id, token } => match auth.verify(token).await {
            Ok(Some(session)) => AdmissionOutcome::Admitted {
                id: id.to_owned(),
                payload: serde_json::to_value(AuthSuccess {
                    authenticated: true,
                })
                .unwrap_or(Value::Null),
                session,
                token: token.to_owned(),
                machine: false,
                login_username: None,
                device_label: String::new(),
            },
            _ => {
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
                AdmissionOutcome::Refused {
                    id: id.to_owned(),
                    sentence: auth_plane::SESSION_REFUSED.to_owned(),
                }
            }
        },
        auth_plane::FirstFrame::Pair { id, .. } => AdmissionOutcome::Pair { id: id.to_owned() },
        auth_plane::FirstFrame::Refused { id } => refused(id),
    }
}
