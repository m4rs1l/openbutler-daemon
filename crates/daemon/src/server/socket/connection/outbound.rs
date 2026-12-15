//! The outbound side: bounded queue, writer task seam, event buffering.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openbutler_protocol::DaemonResponse;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{mpsc, watch};

use super::MAX_QUEUED_OUTPUT_BYTES;
use crate::dispatch::Host;
use crate::logging::{Level, Logger};

#[derive(Default)]
pub(super) struct EventBuffer {
    active: bool,
    frames: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// Tracks this connection's share of `connectedClients`.
pub(super) struct ClientGuard(Arc<Host>);

impl ClientGuard {
    pub(super) fn enter(host: &Arc<Host>) -> Self {
        host.client_enter();
        Self(host.clone())
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.client_exit();
    }
}

/// Tracks this connection's roster entry so a host notification never
/// reaches a closed socket (the source removed a socket on close).
pub(super) struct RosterGuard {
    pub(super) host: Arc<Host>,
    pub(super) id: u64,
}

impl Drop for RosterGuard {
    fn drop(&mut self) {
        self.host.clients().unregister(self.id);
    }
}

/// Sends frames to the writer task, enforcing the byte budget first.
#[derive(Clone)]
pub(super) struct Outbound {
    pub(super) tx: mpsc::Sender<(Vec<u8>, Option<tokio::sync::oneshot::Sender<()>>)>,
    pub(super) queued: Arc<AtomicUsize>,
    pub(super) close: watch::Sender<bool>,
    pub(super) event_buffer: Arc<Mutex<EventBuffer>>,
}

impl Outbound {
    pub(super) async fn send(&self, frame: Vec<u8>) -> Result<(), ()> {
        let length = frame.len();
        self.open_budget(length)?;
        if self.tx.send((frame, None)).await.is_err() {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return Err(());
        }
        Ok(())
    }

    /// Queues the frame and waits until the writer task has written it:
    /// the response that triggers a shutdown must be on the wire first
    /// (the source's `writeResponse` before `setImmediate(requestStop)`).
    pub(super) async fn send_confirmed(&self, frame: Vec<u8>) -> Result<(), ()> {
        let length = frame.len();
        self.open_budget(length)?;
        let (ack, wait) = tokio::sync::oneshot::channel();
        if self.tx.send((frame, Some(ack))).await.is_err() {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return Err(());
        }
        if wait.await.is_err() {
            self.close.send_replace(true);
            return Err(());
        }
        Ok(())
    }

    fn open_budget(&self, length: usize) -> Result<(), ()> {
        let previous = self.queued.fetch_add(length, Ordering::SeqCst);
        if previous + length > MAX_QUEUED_OUTPUT_BYTES {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return Err(());
        }
        Ok(())
    }

    pub(super) fn begin_event_buffer(&self) {
        let mut buffer = self
            .event_buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        buffer.active = true;
        buffer.frames.clear();
        buffer.bytes = 0;
    }

    pub(super) async fn flush_event_buffer(&self) -> Result<(), ()> {
        loop {
            let frame = {
                let mut buffer = self
                    .event_buffer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(frame) = buffer.frames.pop_front() else {
                    buffer.active = false;
                    buffer.bytes = 0;
                    return Ok(());
                };
                buffer.bytes = buffer.bytes.saturating_sub(frame.len());
                frame
            };
            self.send(frame).await?;
        }
    }
}

/// The fan-out seam: the same bounded queue the response path uses,
/// without the await (a publish must never block on a writer task).
impl crate::dispatch::fanout::EventSink for Outbound {
    fn try_send(&self, frame: Vec<u8>) -> bool {
        let length = frame.len();
        {
            let mut buffer = self
                .event_buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if buffer.active {
                if buffer.bytes.saturating_add(length) > MAX_QUEUED_OUTPUT_BYTES {
                    self.close.send_replace(true);
                    return false;
                }
                buffer.bytes += length;
                buffer.frames.push_back(frame);
                return true;
            }
        }
        let previous = self.queued.fetch_add(length, Ordering::SeqCst);
        if previous + length > MAX_QUEUED_OUTPUT_BYTES {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return false;
        }
        if self.tx.try_send((frame, None)).is_err() {
            self.queued.fetch_sub(length, Ordering::SeqCst);
            self.close.send_replace(true);
            return false;
        }
        true
    }
}

/// Serialises one response frame and queues it for the writer task.
pub(super) async fn reply(outbound: &Outbound, response: DaemonResponse) -> Result<(), ()> {
    let mut bytes = serde_json::to_vec(&response).map_err(|_| ())?;
    bytes.push(b'\n');
    outbound.send(bytes).await
}

/// Why a connection is being torn down, in the terms the log records.
/// Typed so the logging policy cannot drift from the call sites: a
/// stringly-typed reason made every routine local disconnect look
/// like a dropped client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DropReason {
    /// The peer ended the connection (EOF, close watch, frame cap).
    Ended,
    /// Lease re-verification failed transiently three ticks running.
    LeaseUnreachable,
    /// The session lease is definitively gone (revoked or disabled).
    LeaseInvalid,
}

impl DropReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ended => "connection ended",
            Self::LeaseUnreachable => "lease unreachable",
            Self::LeaseInvalid => "lease invalid",
        }
    }
}

/// The level a teardown is recorded at, or `None` for silence.
///
/// Lease failures are errors on every door. A routine end is only
/// worth an info line on the remote door: the local pipe also
/// carries the supervisor's own health probes (one `status`
/// request every five seconds), whose closes are not dropped
/// clients and must not flood the error log.
fn drop_log_level(reason: DropReason, door: &str) -> Option<Level> {
    match reason {
        DropReason::LeaseUnreachable | DropReason::LeaseInvalid => Some(Level::Error),
        DropReason::Ended if door == "tcp" => Some(Level::Info),
        DropReason::Ended => None,
    }
}

/// Owns one connection's teardown logging policy: the door it
/// arrived through and, once admission resolves it, the account
/// and session it spoke for.
pub(super) struct ConnectionCloser {
    logger: Logger,
    door: &'static str,
    account: Option<String>,
    session_id: Option<String>,
}

impl ConnectionCloser {
    pub(super) fn new(logger: Logger, door: &'static str) -> Self {
        Self {
            logger,
            door,
            account: None,
            session_id: None,
        }
    }

    pub(super) fn identify(&mut self, username: &str, session_id: &str) {
        self.account = Some(username.to_owned());
        self.session_id = Some(session_id.to_owned());
    }

    /// Tears the write side down and waits for the writer to finish.
    pub(super) async fn close<R: AsyncRead + Unpin>(
        &self,
        outbound: Outbound,
        mut writer_task: tokio::task::JoinHandle<()>,
        reader: &mut R,
        reason: DropReason,
    ) {
        if let Some(level) = drop_log_level(reason, self.door) {
            let mut fields = serde_json::Map::new();
            fields.insert(
                "reason".to_owned(),
                Value::String(reason.as_str().to_owned()),
            );
            fields.insert("door".to_owned(), Value::String(self.door.to_owned()));
            if let Some(account) = &self.account {
                fields.insert("account".to_owned(), Value::String(account.clone()));
            }
            if let Some(session) = &self.session_id {
                fields.insert("session".to_owned(), Value::String(session.clone()));
            }
            self.logger.log(level, "connection.dropped", fields);
        }
        drop(outbound);
        if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
            let _ = writer_task.await;
        }
        // Drain whatever the peer already sent before the socket drops:
        // closing with unread received data turns the FIN into a RST and
        // discards frames the peer has not read on its side yet.
        let mut buf = [0u8; 4096];
        let _ = tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    use tokio::sync::{mpsc, watch};

    use super::super::MAX_QUEUED_OUTPUT_BYTES;
    use super::{DropReason, EventBuffer, Outbound, drop_log_level};
    use crate::dispatch::fanout::EventSink;
    use crate::logging::Level;

    #[tokio::test]
    async fn attach_events_are_buffered_until_the_response_and_snapshot_are_sent() {
        let (tx, mut rx) = mpsc::channel(4);
        let (close, _closed) = watch::channel(false);
        let outbound = Outbound {
            tx,
            queued: Arc::new(AtomicUsize::new(0)),
            close,
            event_buffer: Arc::new(Mutex::new(EventBuffer::default())),
        };
        outbound.begin_event_buffer();
        assert!(outbound.try_send(b"patch-1".to_vec()));
        assert!(outbound.try_send(b"patch-2".to_vec()));
        assert!(
            rx.try_recv().is_err(),
            "events must not precede the response"
        );

        outbound.flush_event_buffer().await.unwrap();
        assert_eq!(
            rx.recv().await.map(|item| item.0),
            Some(b"patch-1".to_vec())
        );
        assert_eq!(
            rx.recv().await.map(|item| item.0),
            Some(b"patch-2".to_vec())
        );
        assert!(outbound.try_send(b"live".to_vec()));
        assert_eq!(rx.recv().await.map(|item| item.0), Some(b"live".to_vec()));
    }

    #[tokio::test]
    async fn output_overflow_marks_the_connection_for_close() {
        let (tx, _rx) = mpsc::channel(1);
        let (close, closed) = watch::channel(false);
        let outbound = Outbound {
            tx,
            queued: Arc::new(AtomicUsize::new(MAX_QUEUED_OUTPUT_BYTES - 1)),
            close,
            event_buffer: Arc::new(Mutex::new(EventBuffer::default())),
        };
        assert!(!outbound.try_send(vec![0; 2]));
        assert!(*closed.borrow());
    }

    #[test]
    fn routine_local_disconnects_stay_silent() {
        assert_eq!(drop_log_level(DropReason::Ended, "pipe"), None);
    }

    #[test]
    fn routine_remote_disconnects_are_info() {
        assert_eq!(drop_log_level(DropReason::Ended, "tcp"), Some(Level::Info));
    }

    #[test]
    fn lease_failures_are_errors_on_every_door() {
        for door in ["tcp", "pipe"] {
            assert_eq!(
                drop_log_level(DropReason::LeaseUnreachable, door),
                Some(Level::Error)
            );
            assert_eq!(
                drop_log_level(DropReason::LeaseInvalid, door),
                Some(Level::Error)
            );
        }
    }

    #[test]
    fn drop_reason_spellings_are_stable() {
        assert_eq!(DropReason::Ended.as_str(), "connection ended");
        assert_eq!(DropReason::LeaseUnreachable.as_str(), "lease unreachable");
        assert_eq!(DropReason::LeaseInvalid.as_str(), "lease invalid");
    }
}
