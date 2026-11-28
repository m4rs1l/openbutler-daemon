//! The remote door: one HTTP listener that upgrades to the framed protocol.
//!
//! The daemon has no browser surface and serves no files. The listener exists
//! so a client that cannot open a raw socket (a browser, an Electron app, a TV
//! application) can still reach the same actions: it upgrades to a WebSocket
//! and speaks exactly the frames the local pipe speaks, with the same
//! admission gate in front — the first message must be `login` or `auth`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;
use axum::routing::get;

use crate::auth::AdminAccount;
use crate::dispatch::Host;
use crate::server::socket::ListenError;
use crate::server::socket::connection::{self, Admission};

use super::stream::WsStream;

#[derive(Clone)]
struct AppState {
    host: Arc<Host>,
    data_dir: PathBuf,
    auth_timeout: Duration,
}

/// Binds the remote listener and serves it until the host stops.
///
/// Refuses to open without an admin account: a port whose first message could
/// create the account would be a takeover window, so the account is created on
/// the host machine before the port exists.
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

/// `GET /api/health`: whether the listener answers at all. It carries no
/// state the host has not already published.
async fn health() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "ok": true }))
}
