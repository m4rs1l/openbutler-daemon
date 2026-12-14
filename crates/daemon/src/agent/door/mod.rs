//! The door seam between dispatch and the turn loop: dispatch accepts a
//! turn and hands it over; everything after that is background work whose
//! failures become notices, never the response — the shape of the legacy
//! `controller.sendMessage` fire-and-forget.
//!
//! This module is the seam itself (`TurnExecutor`); the production
//! sidecar-backed implementation lives in `sidecar.rs`. The seam
//! covers dispatch-facing execution: the kernel still names
//! `crate::sidecar` types (the door error, the call shapes) directly.

mod sidecar;

pub use sidecar::DoorExecutor;
pub(crate) use sidecar::{report_compact_error, report_turn_error};

use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::TurnRequest;

/// What a session-control call (`approve`/`stop`/`answer`) actually
/// did, so dispatch answers `accepted` only when the work landed.
/// The source's silent no-ops are distinguished, never collapsed:
/// a stale id and a missing runner are different facts with
/// different refusal sentences at the dispatch surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControlOutcome {
    /// The pending call matched and was resolved (or, for `stop`, a
    /// runner existed and was asked to end its turn).
    #[default]
    Applied,
    /// A runner exists, but no pending call carries this id.
    StaleId,
    /// The session has no live runner.
    NoRunner,
}

/// What dispatch does with an accepted turn. The receiver is `Arc<Self>`
/// so the spawned task can own a share of the executor.
pub trait TurnExecutor: Send + Sync {
    fn spawn_turn(self: Arc<Self>, session_id: String, request: TurnRequest);
    /// `session.approve`: resolves the pending approval of the session's
    /// running turn (id-guarded). Synchronous: the queue's locks are
    /// all short, never spanning an await, so dispatch stays a sync
    /// surface. Must never spawn the door just to answer.
    fn approve(&self, session_id: &str, approval_id: &str, approved: bool) -> ControlOutcome;
    /// `session.stop`: asks the session's runner to end its turn.
    /// `keep_queue` is the source's `keepQueue === true`: the queued
    /// sends survive the stop; without it they are cancelled.
    /// `Applied` means a runner existed to ask; `StaleId` is unused.
    fn stop(&self, session_id: &str, keep_queue: bool) -> ControlOutcome;
    /// `session.answer`: resolves the session's waiting question
    /// (id-guarded). `None` is the dismissal the source sends.
    fn answer(&self, session_id: &str, question_id: &str, answer: Option<String>)
    -> ControlOutcome;
    /// Whether a session's run is still live (`session.new` refuses to
    /// open a chat while the current one runs).
    fn is_busy(&self, session_id: &str) -> bool;

    /// `session.queue`: steers or removes one queued message of the
    /// session (id-guarded like the source's `manageQueuedMessage`);
    /// the runner's refusals are the client's error text.
    fn manage_queue(
        &self,
        session_id: &str,
        message_id: &str,
        action: crate::agent::QueueAction,
    ) -> Result<(), String>;
    /// `session.compact`: run (or defer) the session's compaction — the
    /// source's fire-and-forget `controller.compact`, whose failures
    /// become `Could not compact the session: …` notices, never the
    /// response.
    fn compact(self: Arc<Self>, session_id: String, recovery: bool);
    /// Whether a session has a live runner without opening one — the
    /// schedule pump's `findSessionController`: the run attaches to the
    /// origin only while that session still exists, and must never
    /// create it just to ask.
    fn has_live_session(&self, session_id: &str) -> bool;

    fn stop_all(&self) {}

    fn busy_count(&self) -> usize {
        0
    }

    fn shutdown(self: Arc<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    /// Spawns a turn and hands back a receiver that settles when the
    /// enqueued turn ends — the schedule pump's awaited
    /// `controller.sendMessage`. `Err` is the turn error (already
    /// noticed on the record), `Ok` the settled run.
    fn spawn_turn_for_event(
        self: Arc<Self>,
        session_id: String,
        request: TurnRequest,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>>;
}
