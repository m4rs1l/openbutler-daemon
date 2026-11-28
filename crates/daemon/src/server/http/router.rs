//! The remote door: one HTTP listener, three surfaces, one contract.
//!
//! - `GET /ws` upgrades to the framed protocol (the streaming door).
//! - `POST /api/login` trades the account password for a device session.
//! - `POST /api/{action}` runs one action with `Authorization: Bearer <token>`
//!   and answers the same envelope the framed door answers.
//! - `GET /api/actions` publishes the catalog, so a client author reads the
//!   surface without reading this crate.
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
    LOGIN_FAILED, LOGIN_THROTTLED, NO_ACCOUNT, SESSION_REFUSED, TOO_MANY_DEVICES,
};
use openbutler_protocol::{DaemonRequest, DaemonResponse, MAX_DAEMON_FRAME_BYTES};
use serde_json::{Value, json};

use crate::auth::sessions::expires_at_iso;
use crate::auth::{AdminAccount, AuthError, SessionStore, now_ms};
use crate::dispatch::Host;
use crate::dispatch::{self, DispatchState};
use crate::server::socket::ListenError;
use crate::server::socket::connection::{self, Admission};
use openbutler_protocol::auth::LoginSuccess;

use super::stream::WsStream;

#[derive(Clone)]
struct AppState {
    host: Arc<Host>,
    data_dir: PathBuf,
    auth_timeout: Duration,
}

/// Binds the remote listener and serves it until the host stops.
pub async fn serve_ws(
    addr: &str,
    host: Arc<Host>,
    data_dir: PathBuf,
    auth_timeout: Duration,
) -> Result<SocketAddr, ListenError> {
    if !AdminAccount::new(&data_dir).is_configured() {
        return Err(ListenError::NoAccount);
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    let app = Router::new()
        .route("/ws", get(upgrade))
        .route("/api/health", get(health))
        .route("/api/actions", get(actions))
        .route("/api/login", post(login))
        .route("/api/{action}", post(run_action))
        .layer(DefaultBodyLimit::max(MAX_DAEMON_FRAME_BYTES))
        .with_state(AppState {
            host: host.clone(),
            data_dir,
            auth_timeout,
        });
    let mut shutdown = host.subscribe_shutdown();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await;
    });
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

/// `GET /api/health`: whether the listener answers at all.
async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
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

    let now = now_ms();
    if state.host.sign_in().is_locked(now) {
        return json_error(StatusCode::TOO_MANY_REQUESTS, LOGIN_THROTTLED);
    }
    match AdminAccount::new(&state.data_dir).verify(username, password) {
        Ok(true) => {
            state.host.sign_in().record_success();
            match SessionStore::new(&state.data_dir).mint(device, now) {
                Ok(issued) => {
                    let answer = LoginSuccess {
                        device_id: issued.id.clone(),
                        token: issued.token.clone(),
                        expires_at: expires_at_iso(&issued),
                    };
                    let body = serde_json::to_value(answer).unwrap_or(Value::Null);
                    (StatusCode::OK, Json(body)).into_response()
                }
                Err(AuthError::TooManySessions) => {
                    json_error(StatusCode::CONFLICT, TOO_MANY_DEVICES)
                }
                Err(error) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
            }
        }
        Ok(false) => {
            state.host.sign_in().record_failure(now);
            json_error(StatusCode::UNAUTHORIZED, LOGIN_FAILED)
        }
        Err(AuthError::NoAccount) => json_error(StatusCode::UNAUTHORIZED, NO_ACCOUNT),
        Err(error) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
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
    let Some(token) = bearer(&headers) else {
        return json_error(StatusCode::UNAUTHORIZED, SESSION_REFUSED);
    };
    let admitted = SessionStore::new(&state.data_dir)
        .verify(token, now_ms())
        .unwrap_or(None)
        .is_some();
    if !admitted {
        return json_error(StatusCode::UNAUTHORIZED, SESSION_REFUSED);
    }
    let request = match bridge_request(&action, &body) {
        Ok(request) => request,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, &message),
    };
    let host = state.host.clone();
    let data_dir = state.data_dir.clone();
    let answered = tokio::task::spawn_blocking(move || {
        let mut dispatch_state = DispatchState::new();
        // A remote client, whichever door it came through: the exposure gate
        // in the dispatcher decides what it may call.
        dispatch_state.set_remote(true);
        dispatch::handle(&host, &data_dir, &mut dispatch_state, &request)
    })
    .await;
    match answered {
        Ok(answer) => envelope_status(StatusCode::OK, answer),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The host could not answer that request.",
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
