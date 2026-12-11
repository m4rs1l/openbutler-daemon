//! Shutdown signals: the operating-system events that ask the host to stop.
//!
//! One platform abstraction, one destination. Every event below resolves the
//! same future and `run` then walks its drain (executor stop, scheduler
//! shutdown, HTTP and connection drain, `host.stopped`). Without this door a
//! service manager's `systemctl stop`, a plain `kill`, or a console close
//! would take the OS default path: immediate termination with no drain at
//! all - the behaviour the graceful-shutdown test pins as a failure.

/// Resolves when the operating system asks the host to stop.
///
/// * Unix: `SIGINT` and `SIGTERM` - Ctrl+C and service managers alike.
/// * Windows: Ctrl+C, Ctrl+Break, console close, logoff and session
///   shutdown - the five console-control events a process can receive. The
///   console-close budget is a few seconds, which is why the drain that
///   follows is deliberately short.
/// * Any other platform: `ctrl_c` as the least common denominator.
///
/// Registration happens per event and can fail independently; a failed
/// registration leaves only that one event unwired and the remaining doors
/// still stop the host. With no door left, the operating system's default
/// action applies - the boot itself never fails over a signal.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt()).ok();
        let mut terminate = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = async {
                match interrupt.as_mut() {
                    Some(stream) => {
                        stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match terminate.as_mut() {
                    Some(stream) => {
                        stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let mut interrupt = windows::ctrl_c().ok();
        let mut brk = windows::ctrl_break().ok();
        let mut close = windows::ctrl_close().ok();
        let mut logoff = windows::ctrl_logoff().ok();
        let mut session = windows::ctrl_shutdown().ok();
        tokio::select! {
            _ = async {
                match interrupt.as_mut() {
                    Some(stream) => {
                        stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match brk.as_mut() {
                    Some(stream) => {
                        stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match close.as_mut() {
                    Some(stream) => {
                        stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match logoff.as_mut() {
                    Some(stream) => {
                        stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match session.as_mut() {
                    Some(stream) => {
                        stream.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
