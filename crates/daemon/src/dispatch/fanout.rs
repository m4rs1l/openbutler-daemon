//! Fan-out: who receives a session's published events, and how one
//! published state reaches them.
//!
//! Source: legacy `attachments` map + `writeEvent` (daemon-host.ts L1461,
//! L4026), read 2026-11-17. The sink trait keeps `dispatch` free of any
//! `server` dependency — the connection implements the trait with its
//! bounded write queue, exactly the budget the response path already uses.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use openbutler_protocol::DAEMON_PROTOCOL_VERSION;
use openbutler_protocol::envelope::DaemonEvent;
use openbutler_protocol::runtime::RuntimeViewData;

use crate::agent::events::{PublishSnapshot, make_session_event, to_snapshot_data};

/// One connection's write path, as fan-out sees it. `false` means the
/// frame was not queued (budget or closed pipe) and the subscription is
/// dropped — the source's `socket.destroy` for an output frame over the
/// limit.
pub trait EventSink: Send + Sync {
    fn try_send(&self, frame: Vec<u8>) -> bool;
}

pub type SharedSink = Arc<dyn EventSink>;

struct Subscriber {
    session_id: String,
    sink: SharedSink,
    baseline: Option<PublishSnapshot>,
}

/// RAII ownership of one fan-out subscription.
pub struct Subscription {
    id: u64,
    fanout: Arc<Fanout>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.fanout.unsubscribe(self.id);
    }
}

/// Subscriptions keyed by a host-minted id; a connection unsubscribes on
/// drop, a failed send unsubscribes immediately.
#[derive(Default)]
/// The roster of session subscriptions a publish walks.
pub struct Fanout {
    next_id: AtomicU64,
    subscribers: RwLock<HashMap<u64, Subscriber>>,
}

impl Fanout {
    /// An empty roster (host-minted ids start here).
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `sink` for `session_id` events; the id is the handle the
    /// owning connection drops with.
    pub fn subscribe(&self, session_id: &str, sink: SharedSink) -> u64 {
        self.insert_subscriber(session_id, sink, None)
    }

    pub fn subscribe_with_baseline(
        &self,
        session_id: &str,
        sink: SharedSink,
        baseline: PublishSnapshot,
    ) -> u64 {
        self.insert_subscriber(session_id, sink, Some(baseline))
    }

    fn insert_subscriber(
        &self,
        session_id: &str,
        sink: SharedSink,
        baseline: Option<PublishSnapshot>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.subscribers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                Subscriber {
                    session_id: session_id.to_owned(),
                    sink,
                    baseline,
                },
            );
        id
    }

    pub fn subscribe_owned(self: &Arc<Self>, session_id: &str, sink: SharedSink) -> Subscription {
        let id = self.subscribe(session_id, sink);
        Subscription {
            id,
            fanout: Arc::clone(self),
        }
    }

    pub fn subscribe_owned_with_baseline(
        self: &Arc<Self>,
        session_id: &str,
        sink: SharedSink,
        baseline: PublishSnapshot,
    ) -> Subscription {
        let id = self.subscribe_with_baseline(session_id, sink, baseline);
        Subscription {
            id,
            fanout: Arc::clone(self),
        }
    }

    /// Removes a subscriber; a rejected sink is dropped on publish.
    pub fn unsubscribe(&self, id: u64) {
        self.subscribers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// Builds the event between two states and queues it for every
    /// subscriber of `session_id`. Returns how many sinks received it.
    /// A sink that refuses a frame is unsubscribed (over-budget output
    /// destroys the socket in the source); a session with no subscribers
    /// costs nothing.
    pub fn publish(
        &self,
        session_id: &str,
        previous: &PublishSnapshot,
        next: &PublishSnapshot,
        runtime: &RuntimeViewData,
    ) -> usize {
        self.publish_next(session_id, Some(previous), next, runtime)
    }

    /// Publishes from each subscriber's own baseline. A missing global
    /// previous state still produces a snapshot for legacy subscribers.
    pub fn publish_next(
        &self,
        session_id: &str,
        previous: Option<&PublishSnapshot>,
        next: &PublishSnapshot,
        runtime: &RuntimeViewData,
    ) -> usize {
        let shared_frame = previous.and_then(|previous| {
            encode_event(make_session_event(
                previous,
                next,
                runtime,
                DAEMON_PROTOCOL_VERSION,
            ))
        });
        let mut delivered = 0;
        let mut failed = Vec::new();
        {
            let mut subscribers = self
                .subscribers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (id, subscriber) in subscribers.iter_mut() {
                if subscriber.session_id != session_id {
                    continue;
                }
                let frame = if let Some(baseline) = subscriber.baseline.as_ref() {
                    encode_event(make_session_event(
                        baseline,
                        next,
                        runtime,
                        DAEMON_PROTOCOL_VERSION,
                    ))
                } else if let Some(frame) = shared_frame.as_ref() {
                    Some(frame.clone())
                } else {
                    encode_event(DaemonEvent::Snapshot {
                        version: DAEMON_PROTOCOL_VERSION,
                        snapshot: to_snapshot_data(next),
                        runtime: runtime.clone(),
                    })
                };
                let Some(frame) = frame else {
                    failed.push(*id);
                    continue;
                };
                if subscriber.sink.try_send(frame) {
                    if subscriber.baseline.is_some() {
                        subscriber.baseline = Some(next.clone());
                    }
                    delivered += 1;
                } else {
                    failed.push(*id);
                }
            }
        }
        if !failed.is_empty() {
            let mut subscribers = self
                .subscribers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in failed {
                subscribers.remove(&id);
            }
        }
        delivered
    }
}

fn encode_event(event: DaemonEvent) -> Option<Vec<u8>> {
    let mut frame = serde_json::to_vec(&event).ok()?;
    frame.push(b'\n');
    Some(frame)
}
