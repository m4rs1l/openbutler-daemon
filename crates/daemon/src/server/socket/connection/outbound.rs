//! The outbound side: bounded queue, writer task seam, event buffering.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use openbutler_protocol::DaemonResponse;
use tokio::sync::{mpsc, watch};

use super::MAX_QUEUED_OUTPUT_BYTES;
use crate::dispatch::Host;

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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    use tokio::sync::{mpsc, watch};

    use super::super::MAX_QUEUED_OUTPUT_BYTES;
    use super::{EventBuffer, Outbound};
    use crate::dispatch::fanout::EventSink;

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
}
