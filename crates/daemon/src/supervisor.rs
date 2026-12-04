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

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use openbutler_protocol::auth::{self as auth_plane, AuthSuccess, FirstFrame, LoginSuccess};
use openbutler_protocol::{DaemonRequest, DaemonResponse, FrameDecoder, MAX_DAEMON_FRAME_BYTES};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::auth::{AuthService, ClientSession};
use crate::dispatch::{self, DispatchState, Host};
use crate::{start_lock, update};

/// The supervisor's port: one pinned default from the protocol, not a
/// digit this file owns.
pub const AGENT_PORT: u16 = openbutler_protocol::DEFAULT_CONTROL_PLANE_PORT;

/// Every lifecycle action on this plane carries the host's own key.
const LIFECYCLE_CAPABILITY: &str = "host.manage";

/// The actions this plane answers. Both are declared in the protocol
/// catalog, so the client's own declaration gate lets them through; a
/// `stop` with `restart: true` means stop-then-start (the same wire rule
/// the host's own stop arm follows), which is how a dead host comes back.
const ACTIONS: [&str; 2] = ["status", "stop"];

/// Serve the control plane until the process dies (it should not).
pub async fn serve(data_dir: PathBuf) -> Result<(), String> {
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
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", AGENT_PORT))
        .await
        .map_err(|error| {
            format!("the control plane could not listen on port {AGENT_PORT}: {error}")
        })?;
    {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "message".to_owned(),
            json!(format!("control plane listening: 0.0.0.0:{AGENT_PORT}")),
        );
        logger.info("host.log", fields);
    }
    loop {
        let (stream, _peer) = listener
            .accept()
            .await
            .map_err(|error| format!("the control plane lost its listener: {error}"))?;
        let data_dir = data_dir.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, host, data_dir).await;
        });
    }
}

/// One admitted connection: the same first-frame rules as the host's own
/// door, then only the four lifecycle actions.
async fn handle_connection<S>(stream: S, host: Arc<Host>, data_dir: PathBuf) -> Result<(), ()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut decoder = FrameDecoder::new(MAX_DAEMON_FRAME_BYTES);
    let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
    let auth = AuthService::new(data_dir.clone(), host.sign_in().clone());
    let mut buffer = vec![0u8; 16 * 1024];

    // Admission: the opening frame is login or auth, exactly as on the
    // host's door - this plane never accepts a frame before identity.
    let admitted = match tokio::time::timeout(
        crate::auth::REMOTE_AUTH_TIMEOUT,
        read_frame(&mut reader, &mut decoder, &mut buffer, &mut pending),
    )
    .await
    {
        Ok(Some(frame)) => admit(&auth, &frame, &data_dir).await,
        _ => Admitted::Denied {
            nack: dispatch::envelope_failure("", auth_plane::REMOTE_FIRST_FRAME_REFUSED),
        },
    };
    let (identity, ack) = match admitted {
        Admitted::Ok { identity, ack } => (identity, ack),
        Admitted::Denied { nack } => {
            let _ = write_frame(&mut writer, &nack).await;
            drop(writer);
            return Ok(());
        }
    };
    if write_frame(&mut writer, &ack).await.is_err() {
        drop(writer);
        return Ok(());
    }

    // The gate rides the connection: the account's role and keys, empty
    // on store failure so the gate denies by default.
    let mut state = DispatchState::new();
    state.set_remote(true);
    state.set_actor(identity.session.id.clone());
    state.set_user(identity.session.user_id.clone());
    if let Ok((role, capabilities)) =
        crate::auth::UserStore::new(&data_dir).role_and_capabilities(&identity.session.user_id)
    {
        state.set_role(&role);
        state.set_capabilities(capabilities);
    }

    loop {
        let Some(frame) = read_frame(&mut reader, &mut decoder, &mut buffer, &mut pending).await
        else {
            break;
        };
        // Revalidate the session per request, the way the host's door does.
        match auth.verify(&identity.token).await {
            Ok(Some(current)) if current.id == identity.session.id => {}
            _ => break,
        }
        let Ok(request) = serde_json::from_slice::<DaemonRequest>(&frame) else {
            let _ = write_frame(
                &mut writer,
                &dispatch::envelope_failure("", "The frame is not a request."),
            )
            .await;
            continue;
        };
        let id = request.id.clone();
        let response = match lifecycle(&mut state, &data_dir, &request).await {
            Ok(payload) => dispatch::envelope_success(&id, payload),
            Err(message) => dispatch::envelope_failure(&id, &message),
        };
        if write_frame(&mut writer, &response).await.is_err() {
            break;
        }
    }
    drop(writer);
    Ok(())
}

/// Serialise one response frame to the write half.
async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    response: &DaemonResponse,
) -> Result<(), ()> {
    let mut bytes = serde_json::to_vec(response).map_err(|_| ())?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await.map_err(|_| ())?;
    writer.flush().await.map_err(|_| ())?;
    Ok(())
}

/// The four actions, gated by the host's own capability key.
async fn lifecycle(
    state: &mut DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
) -> Result<Value, String> {
    if !ACTIONS.contains(&request.action.as_str()) {
        return Err(format!(
            "The control plane answers status, start, stop and restart - not {}.",
            request.action
        ));
    }
    if state.remote && !state.allows(LIFECYCLE_CAPABILITY) {
        crate::audit::note(
            data_dir,
            crate::audit::Evidence {
                event: "audit.refused",
                actor: state.actor(),
                user: state.user(),
                target: &request.action,
                result: "denied",
                code: "capability",
                source: "tcp",
            },
        );
        return Err("Permission denied.".to_owned());
    }
    match request.action.as_str() {
        "status" => {
            let pid = start_lock::host_pid(data_dir).await;
            Ok(json!({
                "supervisorPid": std::process::id(),
                "daemonPid": pid,
                "running": pid.is_some(),
                "port": AGENT_PORT,
            }))
        }
        "stop" => {
            if request.payload.get("restart") == Some(&Value::Bool(true)) {
                restart_host(data_dir).await
            } else {
                stop_host(data_dir).await
            }
        }
        _ => unreachable!("the action set is closed"),
    }
}

/// The admission verdict: either an identity plus its acknowledgment, or
/// the refusal frame the opening earned.
enum Admitted {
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
async fn admit(auth: &AuthService, frame: &[u8], data_dir: &Path) -> Admitted {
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

/// One admitted client.
struct Identity {
    token: String,
    session: ClientSession,
}

/// Start the host if it is down. The spawn is the same guarded primitive
/// the update swap uses: this binary, `run`, name-checked.
pub async fn start_host(data_dir: &Path) -> Result<Value, String> {
    if let Some(pid) = start_lock::host_pid(data_dir).await {
        return Ok(
            json!({ "sentence": format!("The host is already running (pid {pid})."), "pid": pid }),
        );
    }
    let exe = std::env::current_exe()
        .map_err(|error| format!("Could not locate the supervisor's own build: {error}"))?;
    update::spawn_for_restart(&exe)?;
    let pid = wait_for_pid(data_dir, true).await?;
    Ok(json!({ "sentence": format!("The host started (pid {pid})."), "pid": pid }))
}

/// Stop the running host: signal it, then wait for it to leave the lock.
pub async fn stop_host(data_dir: &Path) -> Result<Value, String> {
    let Some(pid) = start_lock::host_pid(data_dir).await else {
        return Ok(json!({ "sentence": "The host is not running.", "pid": Value::Null }));
    };
    terminate(pid)?;
    let stopped = wait_for_gone(pid).await;
    if !stopped {
        return Err(format!("The host (pid {pid}) did not stop in time."));
    }
    Ok(json!({ "sentence": format!("The host stopped (pid {pid})."), "pid": pid }))
}

/// Stop the host if it runs, then start it: a dead host comes back
/// through this door, which is the point of the plane.
pub async fn restart_host(data_dir: &Path) -> Result<Value, String> {
    if let Some(pid) = start_lock::host_pid(data_dir).await {
        terminate(pid)?;
        if !wait_for_gone(pid).await {
            return Err(format!("The host (pid {pid}) did not stop in time."));
        }
    }
    let started = start_host(data_dir).await?;
    Ok(json!({
        "sentence": format!("The host restarted (pid {}).", started["pid"]),
        "pid": started["pid"],
    }))
}

/// Signal one process: SIGTERM on unix (the host drains cleanly),
/// TerminateProcess on Windows - same call in `sysinfo`.
fn terminate(pid: u32) -> Result<(), String> {
    let Ok(mut system) = sysinfo::System::new() else {
        return Err("The process table is unavailable.".to_owned());
    };
    system.refresh_processes(
        sysinfo::ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(pid)]),
        true,
    );
    match system.process(sysinfo::Pid::from_u32(pid)) {
        Some(process) if process.kill() => Ok(()),
        Some(_) => Err(format!("The host (pid {pid}) refused the signal.")),
        None => Ok(()),
    }
}

/// Poll until the host holds the lock (started) or leaves it (stopped).
async fn wait_for_pid(data_dir: &Path, appear: bool) -> Result<u32, String> {
    for _ in 0..80 {
        match start_lock::host_pid(data_dir).await {
            Some(pid) if appear => return Ok(pid),
            None if !appear => return Ok(0),
            _ => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
    Err(if appear {
        "The host did not come up.".to_owned()
    } else {
        "The host did not leave the lock.".to_owned()
    })
}

async fn wait_for_gone(pid: u32) -> bool {
    // A draining host cancels its waits and can take a while to leave;
    // twenty-five seconds is the window before the plane reports failure.
    for _ in 0..100 {
        let Ok(mut system) = sysinfo::System::new() else {
            return false;
        };
        system.refresh_processes(
            sysinfo::ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(pid)]),
            true,
        );
        if system.process(sysinfo::Pid::from_u32(pid)).is_none() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}

/// Read one newline-framed frame, draining anything the previous chunk
/// already carried.
async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    decoder: &mut FrameDecoder,
    buffer: &mut [u8],
    pending: &mut VecDeque<Vec<u8>>,
) -> Option<Vec<u8>> {
    loop {
        if let Some(frame) = pending.pop_front() {
            return Some(frame);
        }
        let read = reader.read(buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        let frames = decoder.append(&buffer[..read]).ok()?;
        pending.extend(frames);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use openbutler_protocol::DaemonRequest;

    fn state_with(capabilities: &[&str]) -> DispatchState {
        let mut state = DispatchState::new();
        state.set_remote(true);
        state.set_actor("sess-test");
        state.set_user("usr-test");
        state.set_role("admin");
        state.set_capabilities(capabilities.iter().map(ToString::to_string));
        state
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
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
}
