//! The turn kernel: the only place that knows all parts of a turn —
//! admission, the model stream, tool execution between steps, and
//! settlement. Subdomains depend on kernel types and their own port
//! traits, never on each other; cross-subdomain work goes through here.
//!
//! This module owns the shared turn types (`TurnRequest`, `TurnRunner`,
//! `SessionState`, …) and the runner's opening/stopping surface; the
//! loop phases live in `turn.rs` (send), `drain.rs` (stream),
//! `execution.rs` (between-step calls), `settle.rs` (save/publish),
//! and `binding.rs` (workspace host resolution).

pub(super) mod binding;
pub(super) mod drain;
pub(super) mod execution;
pub(super) mod settle;
pub(super) mod turn;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use openbutler_protocol::entry::{TurnOutcome, UserEntrySource};
use serde_json::Value;
use tokio::sync::Mutex;

use super::events::PublishSnapshot;
use super::queue;
use super::retry;
use crate::ledger::StepUsageReport;
use crate::sidecar::{DoorError, SidecarDoor};
use crate::state::{SessionRecord, StateError};

/// Host-authored stop: the source has no counter because its loop is
/// SDK-owned; a runaway tool loop must not hold the turn (and the
/// session lock) forever. At 24 steps the turn fails with a notice.
pub(crate) const MAX_TOOL_STEPS: usize = 24;

/// The manual-approval wait when settings do not pin one (legacy
/// `DEFAULT_APPROVAL_TIMEOUT_SECONDS`, L328 — not the tool's 60 s
/// execution default).
pub(crate) const DEFAULT_APPROVAL_TIMEOUT_SECONDS: u64 = 120;

/// One turn's input. The provider block mirrors what the runtime resolves
/// from settings; the transcript keeps only `text` and `source`.
#[derive(Debug, Clone)]
/// One prepared turn: message, provider binding, prompt, and the gate
/// settings read at the turn boundary.
pub struct TurnRequest {
    pub text: String,
    pub source: UserEntrySource,
    pub provider_key: String,
    pub provider_url: Option<String>,
    pub provider_api_key: Option<String>,
    pub model: String,
    /// The assembled system prompt for this turn; `None` sends none.
    pub system: Option<String>,
    /// The chat's workspace — model-only label, never the transcript.
    pub workspace_root: Option<String>,
    /// Raw images from the message; the executor decodes and stores them
    /// before the turn runs (the legacy `enqueueMessage` conversion).
    pub images: Vec<QueuedImage>,
    /// Stored files carried into the transcript and the model message as
    /// references.
    pub attachments: Vec<openbutler_protocol::entry::FileAttachment>,
    /// The resolved policy triple in force (session stamp over the
    /// seeds), captured at the turn boundary; the queue
    /// (`session.approve`) resolves the calls whose gate says it
    /// needs approval.
    pub policy: crate::settings::PolicyTriple,
    /// The shell setting baked into the shell description.
    pub command_shell: Option<String>,
    /// The manual-approval wait in seconds (settings
    /// `approvalTimeoutSeconds`); `None` means the source's 120.
    pub approval_timeout_seconds: Option<u64>,
}

/// One validated image riding a turn until it is stored.
#[derive(Debug, Clone)]
/// A base64 image queued with a send (decoded pre-turn).
pub struct QueuedImage {
    pub base64: String,
    pub media_type: String,
}

/// What a settled turn did — the same stamps `finishTurn` writes.
#[derive(Debug, Clone)]
/// What a settled turn produced (report text or the error).
pub struct TurnReport {
    pub turn_id: String,
    pub outcome: TurnOutcome,
}

/// Failures that stop a turn before or instead of a provider answer. A
/// provider failure is not an error value: it settles the turn `failed`
/// with a notice, exactly like the legacy `runError` path.
#[derive(Debug, thiserror::Error)]
/// Why a turn could not start or settle.
pub enum TurnError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Door(#[from] DoorError),
    #[error("Session not found.")]
    NotFound,
    #[error("The session record could not be read.")]
    Unreadable,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub(crate) struct SessionState {
    pub(crate) record: SessionRecord,
    /// Last persisted record used to merge concurrent disk changes on save.
    pub(crate) baseline: SessionRecord,
    /// Set on every mutation; cleared by a successful save so the periodic
    /// tick never rewrites an unchanged record.
    pub(crate) dirty: bool,
    /// The last persistence failure, surfaced in every publish until a
    /// save succeeds again. Callers that drop the save result still
    /// land here — the roster never silently loses a write.
    pub(crate) save_error: Option<String>,
}

/// One session's turn loop: queue, approvals, questions, and the
/// record it owns while a turn runs.
pub struct TurnRunner {
    pub(crate) door: SidecarDoor,
    pub(crate) data_root: PathBuf,
    pub(crate) session_id: String,
    pub(crate) state: Mutex<SessionState>,
    pub(crate) stop: Arc<AtomicBool>,
    /// Wakes whoever is waiting on the run - a review in flight - when the
    /// owner stops the turn.
    pub(crate) stop_watch: tokio::sync::watch::Sender<bool>,
    /// The backoff before each further attempt while nothing has reached
    /// the transcript (the source's `RETRY_DELAYS_MS`).
    pub(crate) retry_delays: Vec<u64>,
    /// The one pending manual approval while a gate waits (the queue
    /// behind `session.approve`; one at a time, like the source's
    /// `pendingApproval` pair). Std mutex: every critical section here
    /// is short and never spans an await — the wait rides the oneshot.
    pub(crate) approval: std::sync::Mutex<Option<PendingApproval>>,
    /// The one pending model question (the queue behind
    /// `session.answer`; same lock discipline as `approval`). Shared so
    /// the `question` tool's port owns a clone of the same queue.
    pub(crate) question: Arc<std::sync::Mutex<Option<QueuedQuestion>>>,
    /// Wakes the turn owner when a question is queued: `send`'s tool
    /// select publishes the roster frame — the tool waits under the
    /// held `state` lock, where a re-entrant publish would deadlock.
    pub(crate) publish_notify: Arc<tokio::sync::Notify>,
    /// The host this runner publishes live state to (c3). Weak: a runner
    /// must never keep the host alive.
    pub(crate) host: std::sync::Weak<crate::dispatch::Host>,
    /// The last state published to the roster; `None` until the first
    /// publish seeds it (an attach answers with a snapshot of its own).
    /// Std mutex (like `approval`): the sections are short and never
    /// span an await — `publish_now` is synchronous.
    pub(crate) last_published: std::sync::Mutex<Option<PublishSnapshot>>,
    /// Serializes every publish path so queue and turn updates cannot reorder.
    pub(crate) publish_lock: std::sync::Mutex<()>,
    /// The send queue — one lock owns the deque; the drain duty lives
    /// in `drain_active` (an enqueue can never race the idle check).
    pub(crate) scheduler: std::sync::Mutex<Scheduler>,
    /// A drain loop is alive: the enqueue that flips it false→true
    /// starts the loop, so a direct `send` (no loop) still gets its
    /// queued messages drained afterwards.
    pub(crate) drain_active: AtomicBool,
    /// The turn currently running — the admission current for
    /// steering refusals and the busy state `session.queue` reads.
    pub(crate) active_current: std::sync::Mutex<Option<TurnRequest>>,
    /// The chat's workspace binding (the source's
    /// `sessionWorkspaceRoot`): the steering refusal's bypass input.
    pub(crate) session_workspace: std::sync::Mutex<Option<String>>,
    /// A compaction requested while a turn runs: stored under the
    /// `active_current` lock (compact.rs) so the drain's take after
    /// the run can never miss it, and served when the run ends.
    pub(crate) pending_compaction: std::sync::Mutex<Option<bool>>,
    /// The running turn's id — the source's `activeTurnId`, which
    /// stamps notices and roster frames while a run is live.
    pub(crate) active_turn_id: std::sync::Mutex<Option<String>>,
}

/// The queue — the drain duty is the runner's `drain_active` flag.
pub(crate) struct Scheduler {
    pub(crate) turns: std::collections::VecDeque<queue::QueuedTurn>,
}

/// A queued approval awaiting the client's decision.
pub(crate) struct PendingApproval {
    pub(crate) request_id: String,
    /// The wire-shaped request the roster publishes (`pendingApproval`).
    pub(crate) request: openbutler_protocol::session::ToolCallRequest,
    pub(crate) gate_reason: &'static str,
    pub(crate) sender: tokio::sync::oneshot::Sender<bool>,
}

/// A model question waiting for the owner (the `question` tool's queue).
pub(crate) struct QueuedQuestion {
    pub(crate) question_id: String,
    /// The owner-visible text and options the roster publishes.
    pub(crate) text: String,
    pub(crate) options: Option<Vec<String>>,
    pub(crate) sender: tokio::sync::oneshot::Sender<Option<String>>,
}

/// One drained step: the outcome, the streamed reply, the tool
/// calls collected for the host to execute between steps, and the
/// accounting report when the step produced a finished outcome.
pub(crate) struct DrainResult {
    pub(crate) outcome: TurnOutcome,
    pub(crate) reply: String,
    pub(crate) calls: Vec<CollectedCall>,
    pub(crate) usage: Option<StepUsageReport>,
}

/// A model-requested tool call awaiting host execution.
pub(crate) struct CollectedCall {
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) arguments: Value,
}

impl TurnRunner {
    /// Opens an existing session record for turns (bounded, id-verified
    /// read). The door is shared: every session of the host rides one
    /// sidecar process.
    pub async fn open(
        data_root: &Path,
        session_id: &str,
        door: SidecarDoor,
        host: std::sync::Weak<crate::dispatch::Host>,
    ) -> Result<TurnRunner, TurnError> {
        let path = crate::state::record_path(data_root, session_id).ok_or(TurnError::NotFound)?;
        let record =
            crate::state::read_session_record(&path, session_id).ok_or(TurnError::Unreadable)?;
        let baseline = record.clone();
        Ok(TurnRunner {
            door,
            data_root: data_root.to_owned(),
            session_id: session_id.to_owned(),
            state: Mutex::new(SessionState {
                record,
                baseline,
                dirty: false,
                save_error: None,
            }),
            stop: Arc::new(AtomicBool::new(false)),
            retry_delays: retry::RETRY_DELAYS_MS.to_vec(),
            approval: std::sync::Mutex::new(None),
            question: Arc::new(std::sync::Mutex::new(None)),
            publish_notify: Arc::new(tokio::sync::Notify::new()),
            stop_watch: tokio::sync::watch::channel(false).0,
            host,
            last_published: std::sync::Mutex::new(None),
            publish_lock: std::sync::Mutex::new(()),
            scheduler: std::sync::Mutex::new(Scheduler {
                turns: std::collections::VecDeque::new(),
            }),
            drain_active: AtomicBool::new(false),
            active_current: std::sync::Mutex::new(None),
            session_workspace: std::sync::Mutex::new(None),
            pending_compaction: std::sync::Mutex::new(None),
            active_turn_id: std::sync::Mutex::new(None),
        })
    }

    /// Cancels the running turn (the owner's stop). A stop that arrives
    /// between turns is drained at the next admission. A pending
    /// question is dismissed too (the source's stop handler, L1259),
    /// and the queued sends are cancelled unless `keepQueue` was set
    /// (L1256).
    /// Records the state a client was handed at attach, so the first publish of
    /// a turn diffs from it. Without this the first state only seeded the
    /// baseline and the opening chunk of the answer never reached the client.
    pub fn seed_baseline(&self, snapshot: crate::agent::events::PublishSnapshot) {
        *self
            .last_published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
    }

    pub fn stop(&self, keep_queue: bool) {
        self.stop.store(true, Ordering::SeqCst);
        // An abort means an abort: a review waiting on the model is dropped,
        // not waited out.
        let _ = self.stop_watch.send(true);
        let pending = self
            .question
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(pending) = pending {
            let _ = pending.sender.send(None);
        }
        if !keep_queue {
            self.scheduler
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .turns
                .clear();
        }
    }

    /// Overrides the retry backoff table (the source's `delaysMs`
    /// option: tests pass a zero table to retry without waiting).
    pub fn with_retry_delays(mut self, delays: Vec<u64>) -> Self {
        self.retry_delays = delays;
        self
    }
}
