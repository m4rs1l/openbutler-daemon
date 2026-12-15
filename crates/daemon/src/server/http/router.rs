//! The remote door: one HTTP listener, three surfaces, one contract.
//!
//! - `GET /ws` upgrades to the framed protocol (the streaming door).
//! - `POST /api/login` trades the account password for a device session.
//! - `POST /api/{action}` runs one action with `Authorization: Bearer <token>`
//!   and answers the same envelope the framed door answers.
//! - `GET /api/actions` publishes the catalog, so a client author reads the
//!   surface without reading this crate.
//! - `GET /metrics` answers a Prometheus exposition behind the same bearer
//!   the action door uses, so a scraper reads the host's numbers without a
//!   new trust path.
//!
//! Nothing here decides anything: identity is the account store, the session
//! store and the shared sign-in gate; routing is `dispatch`. The listener only
//! turns HTTP into one of those two things, and refuses to open without an
//! admin account (a port whose first call could create the account would be a
//! takeover window).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use openbutler_protocol::auth::{
    ALREADY_SIGNED_IN, LOGIN_THROTTLED, NO_ACCOUNT, SESSION_REFUSED, TOO_MANY_DEVICES,
};
use openbutler_protocol::{DaemonRequest, DaemonResponse, MAX_DAEMON_FRAME_BYTES};
use serde_json::{Value, json};

use crate::auth::{AuthService, UserStore};
use crate::dispatch::Host;
use crate::dispatch::{self, DispatchState};
use crate::server::socket::ListenError;
use crate::server::socket::connection::{self, Admission};
use crate::store::device_sessions::expires_at_iso;
use openbutler_protocol::auth::LoginSuccess;

use super::stream::WsStream;

#[derive(Clone)]
struct AppState {
    host: Arc<Host>,
    data_dir: PathBuf,
    auth_timeout: Duration,
}

/// The unauthenticated login door parses its body before any throttle
/// or store check runs, so it carries its own small body limit instead
/// of the frame cap the whole router wears.
const LOGIN_BODY_LIMIT_BYTES: usize = 16 * 1024;

/// Binds the remote listener and serves it until the host stops.
pub async fn serve_ws(
    addr: &str,
    host: Arc<Host>,
    data_dir: PathBuf,
    auth_timeout: Duration,
) -> Result<SocketAddr, ListenError> {
    if !UserStore::new(&data_dir).is_configured() {
        return Err(ListenError::NoAccount);
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    let app = Router::new()
        .route("/ws", get(upgrade))
        .route("/api/health", get(health))
        .route("/metrics", get(metrics))
        .route("/api/actions", get(actions))
        .route(
            "/api/login",
            post(login).layer(DefaultBodyLimit::max(LOGIN_BODY_LIMIT_BYTES)),
        )
        .route("/api/{action}", post(run_action))
        .layer(DefaultBodyLimit::max(MAX_DAEMON_FRAME_BYTES))
        .with_state(AppState {
            host: host.clone(),
            data_dir,
            auth_timeout,
        });
    let mut shutdown = host.subscribe_shutdown();
    let task_host = host.clone();
    let task = tokio::spawn(async move {
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await;
        if let Err(error) = result {
            task_host.logger().error(
                "host.listen_failed",
                serde_json::json!({"error": error.to_string()})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            task_host.request_shutdown();
        }
    });
    host.track_http_task(task);
    Ok(local)
}

/// `GET /ws`: from here on the connection is frames, not HTTP.
async fn upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.on_upgrade(move |socket| async move {
        connection::run(
            WsStream::new(socket),
            state.host,
            state.data_dir,
            Admission::Remote {
                auth_timeout: state.auth_timeout,
            },
        )
        .await;
    })
}

/// `GET /api/health`: readiness plus the wire/build identity.
async fn health(State(state): State<AppState>) -> Response {
    let ready = state.host.is_ready();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "ok": ready,
            "protocolVersion": openbutler_protocol::DAEMON_PROTOCOL_VERSION,
            "buildId": env!("CARGO_PKG_VERSION"),
        })),
    )
        .into_response()
}

/// `GET /api/actions`: the contract's surface, for anyone writing a client.
async fn actions() -> Json<Value> {
    Json(Value::Array(
        openbutler_protocol::ACTIONS
            .iter()
            .map(|action| action.to_json())
            .collect(),
    ))
}

/// `GET /metrics`: the Prometheus exposition behind the same bearer the
/// action door uses — a scrape reads the host's own numbers, which is a
/// remote read like any other and answers with the same refusal. The
/// scrape also carries the host-wide action counters, so it requires
/// the host's own key (`host.manage`), not merely any live session:
/// a member token that could not read the equivalent dispatch
/// surfaces must not scrape them here either.
async fn metrics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = bearer(&headers) else {
        return json_error(StatusCode::UNAUTHORIZED, SESSION_REFUSED);
    };
    let auth = AuthService::new(state.data_dir.clone(), state.host.sign_in().clone());
    let Some(session) = auth.verify(token).await.ok().flatten() else {
        return json_error(StatusCode::UNAUTHORIZED, SESSION_REFUSED);
    };
    let allowed = crate::auth::UserStore::new(&state.data_dir)
        .role_and_capabilities(&session.user_id)
        .map(|(_, capabilities)| {
            capabilities.contains(
                &openbutler_protocol::Capability::HostManage
                    .as_str()
                    .to_owned(),
            )
        })
        .unwrap_or(false);
    if !allowed {
        return json_error(StatusCode::FORBIDDEN, "Permission denied.");
    }
    let status = state.host.status();
    let body = state.host.metrics().render(&crate::metrics::Gauges {
        ready: state.host.is_ready(),
        uptime_seconds: uptime_seconds(&status.started_at),
        resident_bytes: resident_bytes(),
        log_dropped: state.host.logger().dropped_records(),
    });
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// Seconds since the host's own start stamp. A stamp this build cannot
/// parse answers 0 rather than failing the scrape.
fn uptime_seconds(started_at: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(started_at)
        .map(|start| {
            (chrono::Utc::now() - start.with_timezone(&chrono::Utc))
                .num_seconds()
                .max(0)
        })
        .unwrap_or(0)
}

/// This process's resident set, read fresh on every scrape.
fn resident_bytes() -> u64 {
    let Ok(mut system) = sysinfo::System::new() else {
        return 0;
    };
    let pid = sysinfo::Pid::from_u32(std::process::id());
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system
        .process(pid)
        .map(|process| process.memory())
        .unwrap_or(0)
}

/// `POST /api/login`: the account password once, a device session back.
async fn login(State(state): State<AppState>, body: Bytes) -> Response {
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!("The body must be a JSON object: {error}"),
            );
        }
    };
    let username = value.get("username").and_then(Value::as_str).unwrap_or("");
    let password = value.get("password").and_then(Value::as_str).unwrap_or("");
    let device = value
        .get("device")
        .and_then(Value::as_str)
        .filter(|device| !device.is_empty())
        .unwrap_or("http");
    let auth = crate::auth::AuthService::new(state.data_dir.clone(), state.host.sign_in().clone());
    match auth.login(username, password, device).await {
        Ok(issued) => {
            let answer = LoginSuccess {
                device_id: issued.id.clone(),
                token: issued.token.clone(),
                expires_at: expires_at_iso(&issued),
            };
            let body = serde_json::to_value(answer).unwrap_or(Value::Null);
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(crate::auth::LoginFailure::Throttled) => {
            json_error(StatusCode::TOO_MANY_REQUESTS, LOGIN_THROTTLED)
        }
        Err(crate::auth::LoginFailure::TooMany) => {
            json_error(StatusCode::CONFLICT, TOO_MANY_DEVICES)
        }
        Err(crate::auth::LoginFailure::AlreadySignedIn) => {
            json_error(StatusCode::CONFLICT, ALREADY_SIGNED_IN)
        }
        Err(crate::auth::LoginFailure::NoAccount) => {
            json_error(StatusCode::UNAUTHORIZED, NO_ACCOUNT)
        }
        Err(crate::auth::LoginFailure::Internal) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Sign-in is temporarily unavailable. Retry shortly.",
        ),
        Err(error) => json_error(StatusCode::UNAUTHORIZED, error.message()),
    }
}

/// `POST /api/{action}`: one request, one envelope, the same dispatcher the
/// framed door uses.
async fn run_action(
    State(state): State<AppState>,
    Path(action): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(entry) = openbutler_protocol::find(&action) else {
        return envelope_status(
            StatusCode::NOT_FOUND,
            dispatch::envelope_failure(&request_id(), &format!("Unknown IPC action: {action}")),
        );
    };
    // A streaming action's answer is followed by frames; this door carries one
    // envelope, so it says so instead of answering half of it.
    if entry.streams {
        return envelope_status(
            StatusCode::CONFLICT,
            dispatch::envelope_failure(
                &request_id(),
                "This action streams; use the WebSocket door at /ws.",
            ),
        );
    }
    let Some(_permit) = state.host.try_acquire_http_action() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The host is busy. Retry shortly.",
        );
    };
    let Some(token) = bearer(&headers) else {
        return json_error(StatusCode::UNAUTHORIZED, SESSION_REFUSED);
    };
    let auth = AuthService::new(state.data_dir.clone(), state.host.sign_in().clone());
    let admitted = auth.verify(token).await.ok().flatten();
    let Some(session) = admitted else {
        return json_error(StatusCode::UNAUTHORIZED, SESSION_REFUSED);
    };
    // The framed door's JSON budget, before any parse: a body over
    // the node/depth budget refuses here instead of materializing
    // a multi-megabyte document tree per request.
    if let Err(error) = openbutler_protocol::payload::check_json_budget(&body) {
        return json_error(StatusCode::BAD_REQUEST, &error.to_string());
    }
    let request = match bridge_request(&action, &body) {
        Ok(request) => request,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
    };
    let host = state.host.clone();
    let shutdown_host = host.clone();
    let data_dir = state.data_dir.clone();
    let request_id = request.id.clone();
    let answered = tokio::time::timeout(
        crate::server::DISPATCH_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let mut dispatch_state = DispatchState::new();
            // A remote client, whichever door it came through: the exposure gate
            // in the dispatcher decides what it may call.
            dispatch_state.set_remote(true);
            dispatch_state.set_actor(session.id.clone());
            dispatch_state.set_user(session.user_id.clone());
            // The account's role and keys ride the request; a store failure
            // leaves them empty, and the gate denies by default.
            if let Ok((role, capabilities)) =
                crate::auth::UserStore::new(&data_dir).role_and_capabilities(&session.user_id)
            {
                dispatch_state.set_role(&role);
                dispatch_state.set_capabilities(capabilities);
            }
            let answer = dispatch::handle(&host, &data_dir, &mut dispatch_state, &request);
            // The per-request state dies with this call, so the shutdown
            // ask has to ride the return value: `stop`/`daemon.update`
            // set it, and the WS loop honors it after the ack — this
            // door must convert it before the state is dropped.
            let shutdown = dispatch_state.take_shutdown_request();
            (answer, shutdown)
        }),
    )
    .await;
    match answered {
        Ok(Ok((answer, shutdown))) => {
            if shutdown {
                shutdown_host.request_shutdown();
            }
            let status = match &answer {
                DaemonResponse::Failure { error, .. } => failure_status(error),
                DaemonResponse::Success { .. } => StatusCode::OK,
            };
            envelope_status(status, answer)
        }
        Ok(Err(error)) => {
            state.host.logger().error(
                "http.dispatch_panicked",
                serde_json::json!({"error": error.to_string()})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The host could not answer that request.",
            )
        }
        Err(_elapsed) => envelope_status(
            StatusCode::REQUEST_TIMEOUT,
            dispatch::envelope_failure(&request_id, crate::server::DISPATCH_TIMEOUT_SENTENCE),
        ),
    }
}

/// The `Bearer` token of an `Authorization` header.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// An id for a request the door had to build itself, so every answer - a
/// success or a refusal - carries a distinct one.
fn request_id() -> String {
    format!(
        "http-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    )
}

/// The request a bridge call carries: the body is a full envelope and its
/// action must match the path; no body means a request with an empty payload.
fn bridge_request(action: &str, body: &[u8]) -> Result<DaemonRequest, String> {
    if body.is_empty() {
        return Ok(DaemonRequest::new(request_id(), action));
    }
    let request: DaemonRequest = serde_json::from_slice(body)
        .map_err(|error| format!("The body must be a request envelope: {error}"))?;
    if request.action != action {
        return Err(format!(
            "The path names {action} but the envelope carries {}.",
            request.action
        ));
    }
    Ok(request)
}

/// The status behind a refusal envelope. The dispatch owns the
/// sentence; this door reads its class so `curl -f`, proxies and
/// monitors see what the envelope already carries: a permission
/// refusal is 403, a throttled connection 429, a missing target 404,
/// a conflicting one 409, and every other refusal is the request's
/// own fault at 400. The door's own failures are built with their
/// status above this layer.
fn failure_status(error: &str) -> StatusCode {
    if error == "Permission denied."
        || error == dispatch::SESSION_NOT_YOURS
        || error == "This subagent session is view-only."
        || error == "This IPC client is not attached to that workspace."
        || error.contains("on the host machine only")
    {
        return StatusCode::FORBIDDEN;
    }
    if error == dispatch::RATE_LIMITED {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    if error == dispatch::CHAT_NOT_FOUND
        || error.starts_with("Unknown IPC action")
        || error.contains("No such")
        || error.contains("does not belong")
        || error.contains("not a subagent worker")
    {
        return StatusCode::NOT_FOUND;
    }
    if error == "That username is already taken."
        || error.starts_with("An admin account already exists")
        || error == "Wait for the current run before creating a new chat."
    {
        return StatusCode::CONFLICT;
    }
    StatusCode::BAD_REQUEST
}

fn envelope_status(status: StatusCode, answer: DaemonResponse) -> Response {
    match serde_json::to_value(&answer) {
        Ok(value) => (status, Json(value)).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The host could not render its answer.",
        ),
    }
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::failure_status;
    use axum::http::StatusCode;

    #[test]
    fn refusal_sentences_map_to_their_status_class() {
        // Permission and scope refusals.
        assert_eq!(failure_status("Permission denied."), StatusCode::FORBIDDEN);
        assert_eq!(
            failure_status(crate::dispatch::SESSION_NOT_YOURS),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            failure_status("This subagent session is view-only."),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            failure_status("The listening address is set on the host machine only."),
            StatusCode::FORBIDDEN
        );
        // The connection's own pace.
        assert_eq!(
            failure_status("Too many requests. Retry shortly."),
            StatusCode::TOO_MANY_REQUESTS
        );
        // Missing targets.
        assert_eq!(failure_status("Chat not found."), StatusCode::NOT_FOUND);
        assert_eq!(
            failure_status("Unknown IPC action: nope"),
            StatusCode::NOT_FOUND
        );
        assert_eq!(failure_status("No such user."), StatusCode::NOT_FOUND);
        assert_eq!(
            failure_status("The schedule does not belong to the requested workspace."),
            StatusCode::NOT_FOUND
        );
        // Conflicts.
        assert_eq!(
            failure_status("That username is already taken."),
            StatusCode::CONFLICT
        );
        assert_eq!(
            failure_status("Wait for the current run before creating a new chat."),
            StatusCode::CONFLICT
        );
        // Everything else a dispatch arm refuses is the request's own fault.
        assert_eq!(
            failure_status("username must be a non-empty string under 256 bytes."),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            failure_status("Choose a chat or a session to attach."),
            StatusCode::BAD_REQUEST
        );
    }
}
