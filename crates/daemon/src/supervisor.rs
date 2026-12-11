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

use futures_util::{SinkExt, StreamExt};
use openbutler_protocol::auth::{self as auth_plane, AuthSuccess, FirstFrame, LoginSuccess};
use openbutler_protocol::{DaemonRequest, DaemonResponse, FrameDecoder, MAX_DAEMON_FRAME_BYTES};
use serde_json::{Value, json};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::auth::{AuthService, ClientSession};
use crate::dispatch::{self, DispatchState, Host};
use crate::{start_lock, update};

/// The socket type this plane answers on: the same WebSocket the host's
/// own door speaks, so one client dial covers both doors.
type PlaneSocket = WebSocketStream<tokio::net::TcpStream>;

/// The supervisor's port: one pinned default from the protocol, not a
/// digit this file owns.
pub const AGENT_PORT: u16 = openbutler_protocol::DEFAULT_CONTROL_PLANE_PORT;

/// Every lifecycle action on this plane carries the host's own key.
const LIFECYCLE_CAPABILITY: &str = "host.manage";

/// The actions this plane answers. Each is declared in the protocol
/// catalog, so the client's own declaration gate lets them through; a
/// `stop` with `restart: true` means stop-then-start (the same wire rule
/// the host's own stop arm follows), which is how a dead host comes back.
/// `sandbox` is the container lifecycle: the payload is validated by the
/// pure spec before any transport call.
const ACTIONS: [&str; 4] = ["status", "stop", "daemon.disable", "sandbox"];

/// Serve the control plane on its pinned port until the process dies
/// (it should not).
pub async fn serve(data_dir: PathBuf) -> Result<(), String> {
    serve_on(data_dir, AGENT_PORT).await
}

/// Serve on one port; `0` asks the OS for a free one so a test can run
/// beside a real plane.
pub async fn serve_on(data_dir: PathBuf, port: u16) -> Result<(), String> {
    let (listener, _bound) = bind_plane(port).await?;
    serve_listener(listener, data_dir).await
}

/// Binds the plane's socket and hands back the bound port (`0` becomes
/// whatever the OS picked), so a caller can dial what it just opened.
pub async fn bind_plane(port: u16) -> Result<(tokio::net::TcpListener, u16), String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| format!("the control plane could not listen on port {port}: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("the control plane lost its address: {error}"))?
        .port();
    Ok((listener, bound))
}

/// The operator's stop, written when a host is stopped on purpose so the
/// health pass does not undo the decision. `start`/`restart` clear it: a
/// decision to run again supersedes the decision to stay down.
pub fn user_stopped_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("user_stopped")
}

/// Records an operator stop (the `stop` arm, ordinary stop only).
pub fn mark_user_stopped(data_dir: &Path) {
    let _ = std::fs::write(user_stopped_path(data_dir), b"stopped by the operator\\n");
}

/// Forgets the operator stop (any start path).
pub fn clear_user_stopped(data_dir: &Path) {
    let _ = std::fs::remove_file(user_stopped_path(data_dir));
}

/// One health pass: a missing host is (re)started, an answering host is
/// left alone. The plane runs this forever, so a missed boot or a crash
/// still ends with a serving host - the deploy scripts used to provide
/// the first start by hand, and a reboot would find nobody home. An
/// operator's stop is a decision, not a crash: the pass leaves it alone.
async fn heal_once(data_dir: &Path) -> Result<(), String> {
    if user_stopped_path(data_dir).exists() {
        return Ok(());
    }
    if start_lock::host_pid(data_dir).await.is_none() {
        start_host(data_dir).await.map(|_| ())?;
    }
    Ok(())
}

/// Accepts on an already-bound socket, one WebSocket connection at a
/// time, until the process dies.
pub async fn serve_listener(
    listener: tokio::net::TcpListener,
    data_dir: PathBuf,
) -> Result<(), String> {
    let bound = listener
        .local_addr()
        .map_err(|error| format!("the control plane lost its address: {error}"))?
        .port();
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
    {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "message".to_owned(),
            json!(format!("control plane listening: 127.0.0.1:{bound}")),
        );
        logger.info("host.log", fields);
    }
    // The host is this plane's reason to exist: boot with it and bring it
    // back whenever it goes missing. The pass is cheap (one probe) and
    // idempotent - a host that is starting refuses noisily and the next
    // pass simply finds it answering.
    {
        let health_dir = data_dir.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if let Err(error) = heal_once(&health_dir).await {
                    eprintln!("openbutlerd: supervisor could not bring the host up: {error}");
                }
            }
        });
    }
    loop {
        let (stream, peer) = listener
            .accept()
            .await
            .map_err(|error| format!("the control plane lost its listener: {error}"))?;
        // Loopback is the machine itself, the way the host pipe is: the
        // operating system already proved who is asking.
        let loopback = peer.ip().is_loopback();
        let data_dir = data_dir.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let _ = handle_connection(stream, host, data_dir, loopback).await;
        });
    }
}

/// One admitted connection: the WebSocket handshake first (the client
/// dials `ws://`, exactly as it does for the host's own door), then the
/// same first-frame rules and only the lifecycle actions.
async fn handle_connection(
    stream: tokio::net::TcpStream,
    host: Arc<Host>,
    data_dir: PathBuf,
    loopback: bool,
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
        Ok(Some(frame)) => admit(&auth, &frame, &data_dir, loopback).await,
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
    // Only the empty-user machine marker (the loopback Auth knock)
    // carries the machine identity. A named login on loopback rides
    // its own account's keys like any other door — the loopback
    // address is not an administrator.
    if identity.session.user_id.is_empty() {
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
        // does - only the machine marker has no session to revalidate.
        if !identity.session.user_id.is_empty() {
            match auth.verify(&identity.token).await {
                Ok(Some(current)) if current.id == identity.session.id => {}
                _ => break,
            }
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
        let response = match lifecycle(&mut state, &data_dir, &request).await {
            Ok(payload) => dispatch::envelope_success(&id, payload),
            Err(message) => dispatch::envelope_failure(&id, &message),
        };
        if send_frame(&mut ws, &response).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// One newline-framed JSON answer over the WebSocket, in binary the way
/// the host's own socket sends it.
async fn send_frame(ws: &mut PlaneSocket, response: &DaemonResponse) -> Result<(), ()> {
    let mut bytes = serde_json::to_vec(response).map_err(|_| ())?;
    bytes.push(b'\n');
    ws.send(Message::Binary(bytes.into())).await.map_err(|_| ())
}

/// One request frame off the WebSocket: text and binary both carry the
/// same newline-delimited JSON the decoder expects.
async fn read_ws_frame(
    ws: &mut PlaneSocket,
    decoder: &mut FrameDecoder,
    pending: &mut VecDeque<Vec<u8>>,
) -> Option<Vec<u8>> {
    loop {
        if let Some(frame) = pending.pop_front() {
            return Some(frame);
        }
        match ws.next().await {
            Some(Ok(Message::Text(text))) => {
                let frames = decoder.append(text.as_bytes()).ok()?;
                pending.extend(frames);
            }
            Some(Ok(Message::Binary(bytes))) => {
                let frames = decoder.append(&bytes).ok()?;
                pending.extend(frames);
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

/// The plane's actions, gated by the host's own capability key.
async fn lifecycle(
    state: &mut DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
) -> Result<Value, String> {
    // The docker client is lazy: a host without an engine falls back
    // to the unavailable placeholder, and every answer stays the fixed
    // sentence instead of a half-run.
    match crate::sandbox::DockerTransport::connect() {
        Ok(transport) => lifecycle_with(state, data_dir, request, &transport).await,
        Err(_) => {
            lifecycle_with(
                state,
                data_dir,
                request,
                &crate::sandbox::UnavailableTransport,
            )
            .await
        }
    }
}

/// The action body with the sandbox transport injected: production
/// passes the unavailable placeholder until Task 3 ships docker, tests
/// pass a fake that records what reached it.
async fn lifecycle_with(
    state: &mut DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
    transport: &dyn crate::sandbox::SandboxTransport,
) -> Result<Value, String> {
    if !ACTIONS.contains(&request.action.as_str()) {
        return Err(format!(
            "The control plane answers status, stop, daemon.disable and sandbox - not {}.",
            request.action
        ));
    }
    if !state.is_machine_identity() && !state.allows(LIFECYCLE_CAPABILITY) {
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
        "daemon.disable" => {
            // The plane owns the machine change: remove the login entry,
            // answer, then take the supervision down with it - the removal
            // never lives in the host's dispatch.
            let program = std::env::current_exe().map_err(|error| error.to_string())?;
            match crate::autostart::uninstall(&program) {
                Ok(sentence) => {
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.autostart_changed",
                            actor: state.actor(),
                            user: state.user(),
                            target: "disable",
                            result: "ok",
                            code: "",
                            source: "tcp",
                        },
                    );
                    // The response travels first; the plane exits after it.
                    // The exit belongs to production: a unit test that
                    // reached this arm would otherwise kill its own runner.
                    #[cfg(not(test))]
                    tokio::spawn(async {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        std::process::exit(0);
                    });
                    Ok(json!({
                        "sentence": sentence,
                        "supervisorPid": std::process::id(),
                    }))
                }
                Err(error) => {
                    crate::audit::note(
                        data_dir,
                        crate::audit::Evidence {
                            event: "audit.autostart_changed",
                            actor: state.actor(),
                            user: state.user(),
                            target: "disable",
                            result: "failed",
                            code: &error,
                            source: "tcp",
                        },
                    );
                    Err(error)
                }
            }
        }
        "sandbox" => handle_sandbox(state, data_dir, request, transport).await,
        _ => unreachable!("the action set is closed"),
    }
}

/// The container lifecycle op: decode, validate by the pure spec, then
/// hand the validated request to the transport. Nothing reaches the
/// transport before `validate_create` (or the name check) accepts it.
async fn handle_sandbox(
    state: &DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
    transport: &dyn crate::sandbox::SandboxTransport,
) -> Result<Value, String> {
    // Every refusal on this door lands in the audit chain too: a
    // validated-away create or a dead engine must never be invisible
    // just because the op never reached the transport.
    match handle_sandbox_inner(state, data_dir, request, transport).await {
        Ok(value) => Ok(value),
        Err(error) => {
            let op = request
                .payload
                .get("op")
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = request
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("-");
            sandbox_audit(data_dir, state, op, name, "failed", &error);
            Err(error)
        }
    }
}

async fn handle_sandbox_inner(
    state: &DispatchState,
    data_dir: &Path,
    request: &DaemonRequest,
    transport: &dyn crate::sandbox::SandboxTransport,
) -> Result<Value, String> {
    use crate::sandbox::{
        CreateRequest, WORKSPACE_TARGET, validate_container_name, validate_create,
    };

    let mut payload = request.payload.clone();
    let op = payload
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    payload.remove("op");

    let (value, name) = match op.as_str() {
        "create" => {
            let create: CreateRequest = serde_json::from_value(Value::Object(payload))
                .map_err(|error| format!("Sandbox create refused: {error}"))?;
            validate_create(&create, data_dir)?;
            let name = create.name.clone();
            transport.create(&create).await?;
            (json!({ "op": "create", "name": name.clone() }), name)
        }
        "exec" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            validate_container_name(&name)?;
            // Fail-closed argv rule: a non-empty list of non-empty
            // strings under a bounded size, so a payload can never
            // smuggle a giant or structured command past this door.
            let command: Vec<String> = payload
                .get("command")
                .and_then(Value::as_array)
                .filter(|items| (1..=128).contains(&items.len()))
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.as_str().unwrap_or("").to_owned())
                        .collect::<Vec<_>>()
                })
                .filter(|items: &Vec<String>| {
                    !items.is_empty()
                        && items.iter().all(|item| !item.is_empty())
                        && items.iter().map(String::len).sum::<usize>() <= 32 * 1024
                })
                .ok_or(
                    "Sandbox exec refused: command must be 1-128 non-empty arguments under 32KB.",
                )?;
            // Optional working directory: a container path under the
            // workspace mount, so an exec can never cd into the state
            // set or a foreign tree through this door.
            let working_dir = match payload.get("cwd") {
                None | Some(Value::Null) => None,
                Some(Value::String(cwd)) => {
                    if !cwd.starts_with(WORKSPACE_TARGET)
                        || (cwd.len() > WORKSPACE_TARGET.len()
                            && !cwd[WORKSPACE_TARGET.len()..].starts_with('/'))
                    {
                        return Err(format!(
                            "Sandbox exec refused: cwd must stay under {WORKSPACE_TARGET}."
                        ));
                    }
                    Some(cwd.clone())
                }
                Some(_) => {
                    return Err("Sandbox exec refused: cwd must be a string.".to_owned());
                }
            };
            let output = transport
                .exec(&name, &command, working_dir.as_deref())
                .await?;
            let value = json!({
                "op": "exec",
                "name": name.clone(),
                "stdout": output.stdout,
                "stderr": output.stderr,
                "exitCode": output.exit_code,
            });
            sandbox_audit(data_dir, state, &op, &name, "ok", "");
            return Ok(value);
        }
        "start" | "stop" | "remove" | "inspect" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            validate_container_name(&name)?;
            match op.as_str() {
                "start" => transport.start(&name).await?,
                "stop" => transport.stop(&name).await?,
                "remove" => {
                    // Removal is idempotent (the transport treats a
                    // missing container as the goal state).
                    transport.remove(&name).await?;
                    let value = json!({ "op": "remove", "name": name.clone() });
                    sandbox_audit(data_dir, state, &op, &name, "ok", "");
                    return Ok(value);
                }
                _ => {
                    let info = transport.inspect(&name).await?;
                    let value = json!({ "op": "inspect", "name": name.clone(), "info": info });
                    sandbox_audit(data_dir, state, &op, &name, "ok", "");
                    return Ok(value);
                }
            }
            (json!({ "op": op.clone(), "name": name.clone() }), name)
        }
        _ => return Err(format!("Sandbox request refused: unknown op `{op}`.")),
    };
    sandbox_audit(data_dir, state, &op, &name, "ok", "");
    Ok(value)
}

/// One audit line per lifecycle op: actor, op and container name -
/// never a payload, never a value. Failures carry the refusal
/// sentence as the code so a rejected op is as visible as a done one.
fn sandbox_audit(
    data_dir: &Path,
    state: &DispatchState,
    op: &str,
    name: &str,
    result: &str,
    code: &str,
) {
    crate::audit::note(
        data_dir,
        crate::audit::Evidence {
            event: "audit.sandbox_lifecycle",
            actor: state.actor(),
            user: state.user(),
            target: &format!("{op} {name}"),
            result,
            code,
            source: "tcp",
        },
    );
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
async fn admit(auth: &AuthService, frame: &[u8], data_dir: &Path, loopback: bool) -> Admitted {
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
        FirstFrame::Auth { id, token: _ } if loopback => Admitted::Ok {
            // The machine knocked on its own door: no session to verify,
            // the peer address is the identity.
            identity: Identity {
                token: String::new(),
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
        },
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
    // Any start supersedes a previous operator stop.
    clear_user_stopped(data_dir);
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
    // The operator's stop, on this door too: the health pass must not
    // undo what this stop just did.
    mark_user_stopped(data_dir);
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

    /// A short path on purpose: macOS refuses unix sockets longer than
    /// SUN_LEN, and the platform temp dir overshoots it.
    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::path::PathBuf::from("/tmp").join(format!(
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

    /// The real client crosses the real admission: a knock over a
    /// real WebSocket reaches the handler instead of the first-frame
    /// refusal. The knock once carried no trailing newline, so the
    /// decoder never completed the frame, the admission timed out,
    /// and every account lifecycle op died at the plane with "must
    /// authenticate first".
    #[tokio::test]
    async fn the_clients_knock_reaches_the_handler_over_a_real_socket() {
        let dir = temp_data_dir("knock-e2e");
        let (listener, bound) = bind_plane(0).await.expect("the plane binds");
        let served = tokio::spawn(serve_listener(listener, dir.clone()));
        let client =
            crate::sandbox::client::SandboxClient::with_url(format!("ws://127.0.0.1:{bound}"));
        let mut payload = serde_json::Map::new();
        payload.insert("op".to_owned(), serde_json::json!("inspect"));
        payload.insert(
            "name".to_owned(),
            serde_json::json!("openbutler-sandbox-usr-nonexistent"),
        );
        let outcome = client.sandbox_op(payload).await;
        let text = match outcome {
            Ok(value) => format!("{value:?}"),
            Err(error) => error,
        };
        assert!(
            !text.contains("must authenticate first"),
            "the knock reached the handler: {text}"
        );
        served.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The machine's own door: loopback admits without a session - the
    /// peer address is the identity, the same trust the host pipe carries.
    /// A remote peer with the same marker is refused unchanged. The
    /// frame is the client's own `knock_frame()`, so the client and
    /// this admission test can never drift apart again (an empty token
    /// does not classify as `auth` and the real knock was refused).
    #[tokio::test]
    async fn loopback_admits_the_machine_and_a_remote_peer_still_authenticates() {
        let dir = temp_data_dir("loopback");
        let auth = AuthService::new(dir.clone(), crate::auth::SignInGate::default());
        let frame = crate::sandbox::client::knock_frame().into_bytes();

        match admit(&auth, &frame, &dir, true).await {
            Admitted::Ok { identity, .. } => {
                assert_eq!(identity.session.id, "local", "the machine's own id");
                assert!(
                    identity.session.user_id.is_empty(),
                    "no account rides a loopback connection"
                );
            }
            Admitted::Denied { nack } => panic!("loopback must admit: {nack:?}"),
        }

        match admit(&auth, &frame, &dir, false).await {
            Admitted::Denied { nack } => {
                let text = serde_json::to_string(&nack).unwrap();
                assert!(
                    text.contains("Sign-in needed"),
                    "a remote empty token is refused: {text}"
                );
            }
            Admitted::Ok { .. } => panic!("a remote peer must authenticate"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The plane's own removal: the entry sentence travels in the payload,
    /// and the supervisor names itself so the caller can wait for the exit.
    /// (The delayed exit itself is production-only; see the arm.)
    #[tokio::test]
    async fn uninstall_carries_the_sentence_and_the_supervisor_pid() {
        let dir = temp_data_dir("plane-uninstall");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let result = lifecycle(
            &mut admin,
            &dir,
            &DaemonRequest::new("u-1", "daemon.disable"),
        )
        .await
        .expect("the machine's own removal answers");
        assert!(
            result.get("sentence").and_then(Value::as_str).is_some(),
            "the plane's own sentence rides along: {result}"
        );
        assert_eq!(
            result.get("supervisorPid").and_then(Value::as_u64),
            Some(std::process::id() as u64),
            "the caller learns which process is about to exit"
        );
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

    /// The door end to end, on real sockets: the WebSocket handshake, a
    /// real login through the admission gate, then a status call - the
    /// exact frames the CLI sends, so `restart`'s fallback path is proven
    /// live rather than in a mock.
    #[tokio::test]
    async fn the_control_plane_round_trip_answers_real_frames() {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        let dir = temp_data_dir("roundtrip");

        // An account through the host's own dispatch (the empty store
        // makes this first row the admin whatever role it asks for),
        // with the machine identity the pipe admission carries.
        let host = Host::new();
        let mut state = DispatchState::new();
        state.trust_machine_identity();
        let admin = DaemonRequest::new("t-admin", "user.add")
            .with("username", "admin")
            .with("password", "roundtrip-secret-1")
            .with("role", "admin");
        let answer = dispatch::handle(&host, &dir, &mut state, &admin);
        assert!(
            matches!(answer, DaemonResponse::Success { .. }),
            "the admin account exists: {answer:?}"
        );

        // The plane on an OS-picked port, accepting in the background.
        let (listener, port) = bind_plane(0).await.expect("bind the plane");
        let plane_dir = dir.clone();
        tokio::spawn(async move {
            let _ = serve_listener(listener, plane_dir).await;
        });

        // Dial the same way the client does - a WebSocket to /ws.
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .expect("the plane answers the WebSocket handshake");
        let mut decoder = FrameDecoder::new(MAX_DAEMON_FRAME_BYTES);

        // The login frame, byte for byte what `Client::login` sends.
        let mut login = serde_json::to_vec(
            &DaemonRequest::new("t-login", "login")
                .with("username", "admin")
                .with("password", "roundtrip-secret-1")
                .with("device", "roundtrip-device"),
        )
        .expect("encode the login");
        login.push(b'\n');
        ws.send(Message::Binary(login.into()))
            .await
            .expect("send login");
        let greeting = next_frame(&mut ws, &mut decoder).await;
        let greeting: Value = serde_json::from_slice(&greeting).expect("json login answer");
        assert_eq!(greeting["ok"], true, "the admission accepted: {greeting}");
        assert!(
            greeting["result"]["token"].is_string(),
            "a session token came back: {greeting}"
        );

        // A status call over the same socket - the lifecycle the plane
        // exists for.
        let mut status = serde_json::to_vec(&DaemonRequest::new("t-status", "status"))
            .expect("encode the status");
        status.push(b'\n');
        ws.send(Message::Binary(status.into()))
            .await
            .expect("send status");
        let answer = next_frame(&mut ws, &mut decoder).await;
        let answer: Value = serde_json::from_slice(&answer).expect("json status answer");
        assert_eq!(answer["ok"], true, "the status answered: {answer}");
        assert_eq!(
            answer["result"]["running"], false,
            "no host in a fresh data dir: {answer}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing host is started - the pass reaches the spawn (the name
    /// guard refuses the test binary, which is the proof).
    #[tokio::test]
    async fn the_health_pass_reaches_the_spawn_when_no_host_answers() {
        let dir = temp_data_dir("heal-down");
        let error = heal_once(&dir)
            .await
            .expect_err("no host answers in a fresh data dir, so the pass spawns one");
        assert!(
            error.contains("not openbutlerd"),
            "the pass reached the spawn: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host that answers is left alone: the pass probes, hears it, and
    /// spawns nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_health_pass_leaves_an_answering_host_alone() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = temp_data_dir("heal-up");
        let endpoint = openbutler_protocol::endpoint::endpoint_for(&dir);
        let path = match endpoint.target() {
            openbutler_protocol::endpoint::Endpoint::UnixSocket(path) => path.to_owned(),
            other => panic!("expected a unix pipe, got {other:?}"),
        };
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 2048];
                let _ = stream.read(&mut buffer).await;
                let answer = format!(
                    "{{\"ok\":true,\"version\":{},\"id\":\"t\",\"result\":{{\"pid\":999999}}}}\n",
                    openbutler_protocol::DAEMON_PROTOCOL_VERSION
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });

        heal_once(&dir)
            .await
            .expect("an answering host is not an error, and nothing is spawned");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The operator's stop is a decision: with the marker in place the
    /// health pass must not bring the host back - that was the `stop`
    /// that never stuck.
    #[tokio::test]
    async fn the_health_pass_respects_an_operator_stop() {
        let dir = temp_data_dir("stopped");
        mark_user_stopped(&dir);
        assert!(user_stopped_path(&dir).exists(), "the marker is written");

        heal_once(&dir)
            .await
            .expect("a marked stop is not an error");
        assert!(
            user_stopped_path(&dir).exists(),
            "the pass leaves the decision alone"
        );

        // Any start clears it - and the spawn attempt itself proves the
        // start path ran (the guard refuses the test binary).
        let error = start_host(&dir)
            .await
            .expect_err("the test binary refuses to spawn as a host");
        assert!(
            error.contains("not openbutlerd"),
            "the start reached the spawn: {error}"
        );
        assert!(
            !user_stopped_path(&dir).exists(),
            "a start supersedes the stop"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One newline-framed frame off the test socket.
    async fn next_frame(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        decoder: &mut FrameDecoder,
    ) -> Vec<u8> {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(frames) = decoder.append(text.as_bytes())
                        && let Some(frame) = frames.into_iter().next()
                    {
                        return frame;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    if let Ok(frames) = decoder.append(&bytes)
                        && let Some(frame) = frames.into_iter().next()
                    {
                        return frame;
                    }
                }
                Some(Ok(_)) => continue,
                other => panic!("the plane closed early: {other:?}"),
            }
        }
    }

    /// A transport that records what reached it: the seam the payload
    /// rules must pass before any docker call exists.
    /// The recorded shape of one exec that reached the transport:
    /// container name, argv and optional working directory.
    type RecordedExec = (String, Vec<String>, Option<String>);

    #[derive(Default)]
    struct RecordingTransport {
        created: std::sync::Mutex<Vec<String>>,
        started: std::sync::Mutex<Vec<String>>,
        stopped: std::sync::Mutex<Vec<String>>,
        execs: std::sync::Mutex<Vec<RecordedExec>>,
    }

    impl crate::sandbox::SandboxTransport for RecordingTransport {
        fn create<'a>(
            &'a self,
            request: &'a crate::sandbox::CreateRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            self.created.lock().unwrap().push(request.name.clone());
            Box::pin(std::future::ready(Ok(())))
        }
        fn start<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            self.started.lock().unwrap().push(name.to_owned());
            Box::pin(std::future::ready(Ok(())))
        }
        fn stop<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            self.stopped.lock().unwrap().push(name.to_owned());
            Box::pin(std::future::ready(Ok(())))
        }
        fn inspect<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(format!("{{\"name\":\"{name}\"}}"))))
        }
        fn remove<'a>(
            &'a self,
            _name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>
        {
            Box::pin(std::future::ready(Ok(())))
        }
        fn exec<'a>(
            &'a self,
            name: &'a str,
            command: &'a [String],
            working_dir: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<crate::sandbox::ExecOutput, String>>
                    + Send
                    + 'a,
            >,
        > {
            self.execs.lock().unwrap().push((
                name.to_owned(),
                command.to_vec(),
                working_dir.map(str::to_owned),
            ));
            Box::pin(std::future::ready(Ok(crate::sandbox::ExecOutput {
                stdout: "ok".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            })))
        }
    }

    fn sandbox_request(payload: serde_json::Value) -> DaemonRequest {
        let mut request = DaemonRequest::new("t-sandbox", "sandbox");
        if let Some(object) = payload.as_object() {
            for (key, value) in object {
                request.payload.insert(key.clone(), value.clone());
            }
        }
        request
    }

    fn valid_create_payload() -> serde_json::Value {
        serde_json::json!({
            "op": "create",
            "name": "openbutler-sandbox-alice",
            "labels": [["openbutler.account", "alice"]],
            "mounts": [{
                "source": "/var/lib/openbutler-sandbox/alice/root",
                "target": "/home/openbutler",
                "readonly": false
            }],
            "privileged": false,
            "network": {"Disabled": null}
        })
    }

    #[tokio::test]
    async fn sandbox_create_reaches_the_transport_after_validation() {
        let dir = temp_data_dir("sandbox-create-ok");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let answer = lifecycle_with(
            &mut admin,
            &dir,
            &sandbox_request(valid_create_payload()),
            &transport,
        )
        .await
        .expect("a valid create is accepted");
        assert_eq!(answer["name"], "openbutler-sandbox-alice");
        assert_eq!(
            *transport.created.lock().unwrap(),
            vec!["openbutler-sandbox-alice".to_owned()],
            "the validated request is what reached the transport"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_create_validates_before_the_transport() {
        let dir = temp_data_dir("sandbox-create-refused");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let mut payload = valid_create_payload();
        payload["privileged"] = serde_json::Value::Bool(true);
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("privileged must refuse");
        assert!(error.contains("privileged"), "{error}");
        assert!(
            transport.created.lock().unwrap().is_empty(),
            "a refused payload never reaches the transport"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_state_mounts_never_reach_the_transport() {
        let dir = temp_data_dir("sandbox-state-mount");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let mut payload = valid_create_payload();
        payload["mounts"][0]["source"] = serde_json::json!("/var/lib/openbutler");
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("a state mount must refuse");
        assert!(error.contains("refused"), "{error}");
        assert!(transport.created.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_needs_the_capability_on_a_remote_connection() {
        let dir = temp_data_dir("sandbox-capability");
        let mut member = state_with(&[]);
        let transport = RecordingTransport::default();
        let error = lifecycle_with(
            &mut member,
            &dir,
            &sandbox_request(valid_create_payload()),
            &transport,
        )
        .await
        .expect_err("a member never reaches the socket");
        assert_eq!(error, "Permission denied.");
        assert!(transport.created.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_stop_refuses_a_foreign_container_name() {
        let dir = temp_data_dir("sandbox-foreign-name");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let payload = serde_json::json!({ "op": "stop", "name": "redis" });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("only sandbox containers are addressable");
        assert!(error.contains("not a sandbox container"), "{error}");
        assert!(transport.stopped.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_plane_binds_loopback_only() {
        let (listener, _port) = bind_plane(0).await.expect("bind the plane");
        assert!(
            listener.local_addr().unwrap().ip().is_loopback(),
            "the control plane is machine-local (spec decision #11)"
        );
    }

    #[tokio::test]
    async fn a_refused_sandbox_op_lands_in_audit_as_failed() {
        let dir = temp_data_dir("sandbox-audit-failed");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let payload = serde_json::json!({ "op": "teleport", "name": "openbutler-sandbox-alice" });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("an unknown op refuses");
        assert!(error.contains("unknown op"), "{error}");
        // The refusal is in the audit chain, with the sentence as code.
        fn scan(dir: &Path, hits: &mut Vec<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    scan(&path, hits);
                } else if let Ok(text) = std::fs::read_to_string(&path)
                    && text.contains("sandbox_lifecycle")
                {
                    hits.push(text);
                }
            }
        }
        let mut hits = Vec::new();
        scan(&dir, &mut hits);
        assert!(
            hits.iter().any(|text| text.contains("\"failed\"")
                && text.contains("teleport openbutler-sandbox-alice")
                && text.contains("unknown op")),
            "the refused op is audited as failed with its sentence: {hits:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_unknown_op_is_refused() {
        let dir = temp_data_dir("sandbox-unknown-op");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();
        let payload = serde_json::json!({ "op": "teleport" });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect_err("only known ops run");
        assert!(error.contains("unknown op"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sandbox_exec_routes_the_argv_and_pins_the_bounds() {
        let dir = temp_data_dir("sandbox-exec");
        let mut admin = state_with(&[LIFECYCLE_CAPABILITY]);
        let transport = RecordingTransport::default();

        let payload = serde_json::json!({
            "op": "exec",
            "name": "openbutler-sandbox-alice",
            "command": ["sh", "-c", "echo hi"]
        });
        let answer = lifecycle_with(&mut admin, &dir, &sandbox_request(payload), &transport)
            .await
            .expect("a bounded argv runs");
        assert_eq!(answer["stdout"], "ok");
        assert_eq!(
            *transport.execs.lock().unwrap(),
            vec![(
                "openbutler-sandbox-alice".to_owned(),
                vec!["sh".to_owned(), "-c".to_owned(), "echo hi".to_owned()],
                None
            )],
            "the validated argv is what reached the transport"
        );

        // A cwd under the workspace mount travels; a foreign one refuses.
        let with_cwd = serde_json::json!({
            "op": "exec",
            "name": "openbutler-sandbox-alice",
            "command": ["pwd"],
            "cwd": "/home/openbutler/src"
        });
        lifecycle_with(&mut admin, &dir, &sandbox_request(with_cwd), &transport)
            .await
            .expect("a mounted cwd runs");
        assert_eq!(
            transport.execs.lock().unwrap().last().unwrap().2,
            Some("/home/openbutler/src".to_owned())
        );
        let bad_cwd = serde_json::json!({
            "op": "exec",
            "name": "openbutler-sandbox-alice",
            "command": ["pwd"],
            "cwd": "/etc"
        });
        let error = lifecycle_with(&mut admin, &dir, &sandbox_request(bad_cwd), &transport)
            .await
            .expect_err("a foreign cwd refuses");
        assert!(error.contains("cwd must stay under"), "{error}");

        // The bounds: empty, oversized and non-string payloads refuse
        // before the transport sees anything.
        for bad in [
            serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": []}),
            serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": ["sh", 7]}),
            serde_json::json!({"op": "exec", "name": "openbutler-sandbox-alice", "command": ["sh", ""]}),
        ] {
            let before = transport.execs.lock().unwrap().len();
            let error = lifecycle_with(&mut admin, &dir, &sandbox_request(bad), &transport)
                .await
                .expect_err("the bounds refuse");
            assert!(error.contains("Sandbox exec refused"), "{error}");
            assert_eq!(transport.execs.lock().unwrap().len(), before);
        }

        // A foreign container name never reaches the argv either.
        let error = lifecycle_with(
            &mut admin,
            &dir,
            &sandbox_request(serde_json::json!({"op": "exec", "name": "redis", "command": ["sh"]})),
            &transport,
        )
        .await
        .expect_err("only sandbox containers are addressable");
        assert!(error.contains("not a sandbox container"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
