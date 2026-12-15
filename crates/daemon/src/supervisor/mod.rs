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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio_tungstenite::WebSocketStream;

use crate::dispatch::Host;
use crate::start_lock;

mod admission;
mod frame_io;
mod host;
mod lifecycle;
mod sandbox_ops;

pub use host::{restart_host, start_host, stop_host};

#[cfg(test)]
use lifecycle::{lifecycle, lifecycle_with};

/// The socket type this plane answers on: the same WebSocket the host's
/// own door speaks, so one client dial covers both doors.
type PlaneSocket = WebSocketStream<tokio::net::TcpStream>;

/// The supervisor's port: one pinned default from the protocol, not a
/// digit this file owns.
pub const AGENT_PORT: u16 = openbutler_protocol::DEFAULT_CONTROL_PLANE_PORT;

/// Every lifecycle action on this plane carries the host's own key.
pub(super) const LIFECYCLE_CAPABILITY: &str = "host.manage";

/// The actions this plane answers. Each is declared in the protocol
/// catalog, so the client's own declaration gate lets them through; a
/// `stop` with `restart: true` means stop-then-start (the same wire rule
/// the host's own stop arm follows), which is how a dead host comes back.
/// `sandbox` is the container lifecycle: the payload is validated by the
/// pure spec before any transport call.
pub(super) const ACTIONS: [&str; 4] = ["status", "stop", "daemon.disable", "sandbox"];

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

pub(crate) use admission::{ensure_plane_token, read_plane_token};
/// The operator's stop, written when a host is stopped on purpose so the
/// health pass does not undo the decision. `start`/`restart` clear it: a
/// decision to run again supersedes the decision to stay down.
pub fn user_stopped_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("user_stopped")
}

/// Records an operator stop (the `stop` arm, ordinary stop only).
pub fn mark_user_stopped(data_dir: &Path) -> Result<(), String> {
    std::fs::write(user_stopped_path(data_dir), b"stopped by the operator\n")
        .map_err(|error| format!("Could not record the operator stop: {error}"))
}

/// Forgets the operator stop (any start path).
pub fn clear_user_stopped(data_dir: &Path) -> Result<(), String> {
    match std::fs::remove_file(user_stopped_path(data_dir)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Could not clear the operator stop marker: {error}")),
    }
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
    let logger = crate::logging::Logger::for_data_dir(&data_dir);
    host.set_logger(logger.clone());
    if let Err(error) = host.reload_settings(&data_dir) {
        logger.error(
            "host.log",
            serde_json::json!({"message": format!("settings are unreadable; serving the control plane on defaults: {error}")}).as_object().cloned().unwrap_or_default(),
        );
    }
    // The machine credential exists before the first knock can
    // arrive; without one the loopback machine arm stays shut and
    // only named logins ride this plane.
    let plane_token = ensure_plane_token(&data_dir);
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
        let heal_logger = logger.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if let Err(error) = heal_once(&health_dir).await {
                    heal_logger.error(
                        "supervisor.heal_failed",
                        serde_json::json!({"error": error})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
            }
        });
    }
    loop {
        let (stream, peer) = listener
            .accept()
            .await
            .map_err(|error| format!("the control plane lost its listener: {error}"))?;
        // Loopback is necessary for the machine credential below but
        // never sufficient: the peer address proves no OS user, so
        // admission still demands the credential file's token.
        let loopback = peer.ip().is_loopback();
        let data_dir = data_dir.clone();
        let host = host.clone();
        let plane_token = plane_token.clone();
        tokio::spawn(async move {
            let _ = admission::handle_connection(
                stream,
                host,
                data_dir,
                loopback,
                plane_token.as_deref(),
            )
            .await;
        });
    }
}

#[cfg(test)]
mod tests;
