//! Origin subscriptions: which executor is listening for which origin.
//!
//! In-memory only (spec: remote client executor, faz8a task 3): the
//! registry never persists and never holds secrets — a slot exists
//! exactly while the origin's connection does. One live executor per
//! origin: a newer subscribe displaces the older handle, which closes
//! its channel, so the displaced pump exits on its next receive
//! instead of stealing jobs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use openbutler_protocol::job::JobResult;
use tokio::sync::{mpsc, oneshot};

/// What a subscribed origin's connection carries: the outbound lane the
/// daemon writes commands on, and the pending job results keyed by job
/// id (registered by the caller that offers a job, completed by the
/// pump on `job.result`).
#[derive(Debug, Clone)]
pub struct OriginHandle {
    /// Daemon → origin frames (`job.offer`, `job.cancel`, …).
    pub to_origin: mpsc::UnboundedSender<Vec<u8>>,
    /// In-flight jobs; the pump completes each on its `job.result`.
    pub pending: Arc<Mutex<HashMap<String, oneshot::Sender<JobResult>>>>,
}

/// One slot per origin id.
#[derive(Debug, Default)]
pub struct OriginRegistry {
    slots: Mutex<HashMap<String, OriginHandle>>,
}

impl OriginRegistry {
    /// Registers `handle` for `origin`, displacing any older slot: the
    /// displaced handle drops here, its channel closes, and the old
    /// pump ends — newest wins, never two live executors for one
    /// origin.
    pub fn subscribe(&self, origin: &str, handle: OriginHandle) {
        let displaced = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.insert(origin.to_owned(), handle)
        };
        // Dropping outside the lock: the channel closes as soon as the
        // displaced pump observes it, with no lock held across that.
        drop(displaced);
    }

    /// The live handle for `origin`, if an executor is subscribed.
    pub fn get(&self, origin: &str) -> Option<OriginHandle> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.get(origin).cloned()
    }

    /// Removes the slot when the origin's connection ends.
    pub fn drop_origin(&self, origin: &str) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.remove(origin);
    }

    /// Removes the slot only while it is still `sender`'s — the pump's
    /// exit path. A newer subscribe must never lose its slot to an
    /// older connection's teardown (re-subscribe during disconnect).
    pub fn drop_origin_if_current(&self, origin: &str, sender: &mpsc::UnboundedSender<Vec<u8>>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slots
            .get(origin)
            .is_some_and(|handle| handle.to_origin.same_channel(sender))
        {
            slots.remove(origin);
        }
    }
}

/// The process-global registry the connection pump and the job router
/// share — no reference threading through `Host`.
pub fn registry() -> &'static OriginRegistry {
    static REGISTRY: OnceLock<OriginRegistry> = OnceLock::new();
    REGISTRY.get_or_init(OriginRegistry::default)
}

/// Where a call with this workspace origin runs (spec: remote client
/// executor, faz8a task 4).
#[derive(Debug)]
pub enum RouteDecision {
    /// This daemon's own machine — or a legacy record with no origin.
    Local,
    /// A subscribed origin's live pump.
    Remote(OriginHandle),
    /// The origin is known but no executor answered: the caller
    /// produces the pinned missing-origin sentence.
    Offline,
}

/// Picks the backend for a workspace origin. Pure: registry reads
/// only — the daemon's own machine and the empty origins legacy
/// records carry never route remote.
pub fn route_origin(
    origin: &str,
    daemon_origin: &str,
    executors: &OriginRegistry,
) -> RouteDecision {
    if origin.is_empty() || origin == daemon_origin {
        return RouteDecision::Local;
    }
    match executors.get(origin) {
        Some(handle) => RouteDecision::Remote(handle),
        None => RouteDecision::Offline,
    }
}
