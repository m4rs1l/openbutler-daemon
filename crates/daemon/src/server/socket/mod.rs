//! The framed socket door: the local pipe and the remote TCP listener.
//!
//! The accept loop binds the endpoint, hands every accepted connection to a
//! task, and stops when the host requests shutdown. Framing, the frame cap,
//! and per-socket backpressure live in the connection module; action routing
//! lives in `dispatch` — this module only moves bytes to and from sockets.

pub(crate) mod connection;
mod endpoint;

pub use endpoint::{Endpoint, ResolvedEndpoint, endpoint_for};

use std::sync::Arc;

use tokio::sync::watch;

use crate::dispatch::Host;

/// Why the remote door did not open.
#[derive(Debug, thiserror::Error)]
pub enum ListenError {
    /// No admin account exists, so no remote client could ever sign in. The
    /// host keeps running locally; the account is created on this machine.
    #[error("{}", openbutler_protocol::auth::NO_ACCOUNT)]
    NoAccount,
    /// The address could not be bound.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Serves the IPC endpoint until the host requests shutdown.
///
/// A bind failure (endpoint already taken) is returned to the caller as an
/// I/O error; a malformed frame or a breached frame cap closes only that
/// connection, never the server.
pub async fn serve(
    endpoint: ResolvedEndpoint,
    host: Arc<Host>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let data_dir = endpoint.data_dir().to_path_buf();

    // The platforms wait for a client differently, so the wait is split
    // here: Windows creates a fresh pipe instance per wait (the connected
    // instance is handed to a task, and the next client needs a new one),
    // while Unix keeps a single listener alive across accepts so a
    // connection being served never hides the next one. The spawn and the
    // shutdown branch are identical on both sides.
    #[cfg(windows)]
    {
        let mut first = true;
        loop {
            let server = bind(&endpoint, first)?;
            first = false;
            host.mark_ready();
            // `NamedPipeServer::connect` is the accept-equivalent: it waits
            // for a client. The future owns the instance so the branch can
            // hand the connected stream to a task.
            let wait_for_client = async move { server.connect().await.map(|()| server) };
            tokio::select! {
                changed = shutdown.changed() => {
                    // Either the host asked to stop, or the sender is gone.
                    let _ = changed;
                    return Ok(());
                }
                connected = wait_for_client => {
                    let stream = connected?;
                    let connection_host = host.clone();
                    let data_dir = data_dir.clone();
                    host.spawn_connection(async move {
                        connection::run(
                            stream,
                            connection_host,
                            data_dir,
                            connection::Admission::Local,
                        )
                        .await;
                    });
                }
            }
        }
    }

    #[cfg(unix)]
    {
        let listener = bind(&endpoint)?;
        host.mark_ready();
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    let _ = changed;
                    return Ok(());
                }
                accepted = listener.accept() => {
                    let (stream, _peer) = accepted?;
                    let connection_host = host.clone();
                    let data_dir = data_dir.clone();
                    host.spawn_connection(async move {
                        connection::run(
                            stream,
                            connection_host,
                            data_dir,
                            connection::Admission::Local,
                        )
                        .await;
                    });
                }
            }
        }
    }
}

/// Binds one listener instance for the endpoint (platform transport lives
/// in this function only). The first Windows instance claims the name
/// exclusively: a squatter holding it fails the server closed instead of
/// sharing clients with it. Later instances of this same server need the
/// name open and must not carry the claim.
#[cfg(windows)]
fn bind(
    endpoint: &ResolvedEndpoint,
    first: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(first)
        .create(endpoint.socket_name())
}

#[cfg(unix)]
fn bind(endpoint: &ResolvedEndpoint) -> std::io::Result<tokio::net::UnixListener> {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;

    let path = endpoint.socket_name();
    match std::os::unix::net::UnixStream::connect(&path) {
        Ok(_) => {
            return Err(std::io::Error::new(
                ErrorKind::AddrInUse,
                "the OpenButler IPC endpoint is already in use",
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
            std::fs::remove_file(&path)?;
        }
        Err(error) => return Err(error),
    }
    let listener = tokio::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
