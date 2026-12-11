//! The agent turn loop: admission → model stream → transcript → settlement.
//!
//! Source: legacy `src/agent-session.ts` (`runQueuedMessages`, `addUserEntry`,
//! `finishTurn`, the streamed-entry helpers). What lives here and what does
//! not:
//!
//! - **One turn at a time.** `send` serialises on the session state; the
//!   visible queue, steering admission and compaction arrive with the
//!   runtime slice.
//! - **Persistence has two forced points** — the admission save (a user
//!   message must survive a crash while the model is still thinking) and
//!   the settlement save — plus a best-effort 1 s dirty save during the
//!   stream (the legacy debounce's role).
//! - **The system prompt and its context are landed** (`prompt`,
//!   `memory`, `skills`, `context`); the batch loop executes tools host-side
//!   between steps, while the visible queue and the approval API live
//!   in their own modules.

mod approval;
mod compaction;
pub mod context;
pub mod door;
mod entry;
pub mod events;
mod kernel;
pub mod memory;
pub mod prompt;
mod question;
pub mod queue;
mod retry;
mod review;
pub mod skills;

pub use door::TurnExecutor;
pub use queue::QueueAction;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::Utc;
use openbutler_protocol::SessionEntryMeta;
use openbutler_protocol::entry::{NoticeTone, SessionEntry, TurnOutcome, UserEntrySource};
use openbutler_protocol::session::{
    ToolCallRequest, ToolChange, ToolData, ToolEffect, ToolNetwork, ToolOutbound, ToolReversible,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::ledger::{LedgerWriter, StepUsageReport, UsageInput};
use crate::sidecar::{DoorError, SidecarDoor, sidecar_call};
use crate::state::{self, SessionRecord, StateError};
use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::format::format_tool_result;
use crate::tool_runtime::pipeline::{
    ApprovalOutcome, AskFuture, AskPort, GateDecision, GateReason, ToolCallContext,
    proposal_failure, run_tool_call, stop_result, stopped_result,
};
use entry::{finish_user_entry, push_notice, settle_tool_entry};
use events::PublishSnapshot;
use kernel::binding::account_is_unrestricted;
use kernel::settle::BusyGuard;
use queue::push_user_entry;

/// Host-authored stop: the source has no counter because its loop is
/// SDK-owned; a runaway tool loop must not hold the turn (and the
/// session lock) forever. At 24 steps the turn fails with a notice.
const MAX_TOOL_STEPS: usize = 24;

/// The manual-approval wait when settings do not pin one (legacy
/// `DEFAULT_APPROVAL_TIMEOUT_SECONDS`, L328 — not the tool's 60 s
/// execution default).
const DEFAULT_APPROVAL_TIMEOUT_SECONDS: u64 = 120;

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
    /// The approval policy in force, captured at the turn boundary from
    /// settings; the queue (`session.approve`) resolves the calls whose
    /// gate says it needs approval.
    pub approval_mode: crate::settings::ApprovalMode,
    /// The shell setting baked into the execute_command description.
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
    record: SessionRecord,
    /// Last persisted record used to merge concurrent disk changes on save.
    baseline: SessionRecord,
    /// Set on every mutation; cleared by a successful save so the periodic
    /// tick never rewrites an unchanged record.
    dirty: bool,
}

/// One session's turn loop: queue, approvals, questions, and the
/// record it owns while a turn runs.
pub struct TurnRunner {
    door: SidecarDoor,
    data_root: PathBuf,
    session_id: String,
    state: Mutex<SessionState>,
    stop: Arc<AtomicBool>,
    /// Wakes whoever is waiting on the run - a review in flight - when the
    /// owner stops the turn.
    stop_watch: tokio::sync::watch::Sender<bool>,
    /// The backoff before each further attempt while nothing has reached
    /// the transcript (the source's `RETRY_DELAYS_MS`).
    retry_delays: Vec<u64>,
    /// The one pending manual approval while a gate waits (the queue
    /// behind `session.approve`; one at a time, like the source's
    /// `pendingApproval` pair). Std mutex: every critical section here
    /// is short and never spans an await — the wait rides the oneshot.
    approval: std::sync::Mutex<Option<PendingApproval>>,
    /// The one pending model question (the queue behind
    /// `session.answer`; same lock discipline as `approval`). Shared so
    /// the `question` tool's port owns a clone of the same queue.
    question: Arc<std::sync::Mutex<Option<QueuedQuestion>>>,
    /// Wakes the turn owner when a question is queued: `send`'s tool
    /// select publishes the roster frame — the tool waits under the
    /// held `state` lock, where a re-entrant publish would deadlock.
    publish_notify: Arc<tokio::sync::Notify>,
    /// The host this runner publishes live state to (c3). Weak: a runner
    /// must never keep the host alive.
    host: std::sync::Weak<crate::dispatch::Host>,
    /// The last state published to the roster; `None` until the first
    /// publish seeds it (an attach answers with a snapshot of its own).
    /// Std mutex (like `approval`): the sections are short and never
    /// span an await — `publish_now` is synchronous.
    last_published: std::sync::Mutex<Option<PublishSnapshot>>,
    /// Serializes every publish path so queue and turn updates cannot reorder.
    publish_lock: std::sync::Mutex<()>,
    /// The send queue — one lock owns the deque; the drain duty lives
    /// in `drain_active` (an enqueue can never race the idle check).
    scheduler: std::sync::Mutex<Scheduler>,
    /// A drain loop is alive: the enqueue that flips it false→true
    /// starts the loop, so a direct `send` (no loop) still gets its
    /// queued messages drained afterwards.
    drain_active: AtomicBool,
    /// The turn currently running — the admission current for
    /// steering refusals and the busy state `session.queue` reads.
    active_current: std::sync::Mutex<Option<TurnRequest>>,
    /// The chat's workspace binding (the source's
    /// `sessionWorkspaceRoot`): the steering refusal's bypass input.
    session_workspace: std::sync::Mutex<Option<String>>,
    /// A compaction requested while a turn runs: stored under the
    /// `active_current` lock (compact.rs) so the drain's take after
    /// the run can never miss it, and served when the run ends.
    pending_compaction: std::sync::Mutex<Option<bool>>,
    /// The running turn's id — the source's `activeTurnId`, which
    /// stamps notices and roster frames while a run is live.
    active_turn_id: std::sync::Mutex<Option<String>>,
}

/// The queue — the drain duty is the runner's `drain_active` flag.
struct Scheduler {
    turns: std::collections::VecDeque<queue::QueuedTurn>,
}

/// A queued approval awaiting the client's decision.
struct PendingApproval {
    request_id: String,
    /// The wire-shaped request the roster publishes (`pendingApproval`).
    request: openbutler_protocol::session::ToolCallRequest,
    gate_reason: &'static str,
    sender: tokio::sync::oneshot::Sender<bool>,
}

/// A model question waiting for the owner (the `question` tool's queue).
struct QueuedQuestion {
    question_id: String,
    /// The owner-visible text and options the roster publishes.
    text: String,
    options: Option<Vec<String>>,
    sender: tokio::sync::oneshot::Sender<Option<String>>,
}

/// One drained step: the outcome, the streamed reply, the tool
/// calls collected for the host to execute between steps, and the
/// accounting report when the step produced a finished outcome.
pub(crate) struct DrainResult {
    outcome: TurnOutcome,
    reply: String,
    calls: Vec<CollectedCall>,
    usage: Option<StepUsageReport>,
}

/// A model-requested tool call awaiting host execution.
pub(crate) struct CollectedCall {
    call_id: String,
    name: String,
    arguments: Value,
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
        let path = state::record_path(data_root, session_id).ok_or(TurnError::NotFound)?;
        let record = state::read_session_record(&path, session_id).ok_or(TurnError::Unreadable)?;
        let baseline = record.clone();
        Ok(TurnRunner {
            door,
            data_root: data_root.to_owned(),
            session_id: session_id.to_owned(),
            state: Mutex::new(SessionState {
                record,
                baseline,
                dirty: false,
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

#[cfg(test)]
mod review_id_tests {
    use super::review::review_id;

    #[test]
    fn every_review_call_gets_its_own_id() {
        let first = review_id("ses-CSTDN0000");
        let second = review_id("ses-CSTDN0000");
        assert_ne!(first, second, "two reviews must not share one route");
        assert!(first.starts_with("ses-CSTDN0000-rv"), "{first}");
    }
}

#[cfg(test)]
mod workspace_host_tests {
    // Test fixtures speak with expect, the convention every test file
    // in this crate carries.
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::kernel::binding::workspace_host_for;
    use openbutler_protocol::session::{ExecutionHost, WorkspaceKind};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ob-test-ws-host-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    /// A session file bound to `workspace_id`, the shape the dispatch
    /// tests write (meta fields flat, `workspaceId` among them).
    fn write_bound_session(dir: &std::path::Path, sid: &str, workspace_id: &str) {
        let session_dir = dir.join("sessions").join(sid);
        std::fs::create_dir_all(&session_dir).expect("session dir");
        let body = format!(
            "{{\n  \"version\": 1,\n  \"id\": \"{sid}\",\n  \"title\": \"host test\",\n  \"createdAt\": \"2026-12-06T00:00:00.000Z\",\n  \"updatedAt\": \"2026-12-06T00:00:00.000Z\",\n  \"lastActivityAt\": \"2026-12-06T00:05:00.000Z\",\n  \"providerId\": \"p\",\n  \"modelId\": \"m\",\n  \"workspaceRoot\": \"C:/work/ws\",\n  \"workspaceId\": \"{workspace_id}\",\n  \"hasUserMessage\": true,\n  \"preview\": \"x\",\n  \"firstUserMessage\": \"start\",\n  \"lastAssistantMessage\": \"done\",\n  \"entries\": [\n    {{ \"kind\": \"user\", \"text\": \"start\", \"source\": \"terminal\" }}\n  ],\n  \"conversation\": [\n    {{ \"role\": \"user\", \"content\": \"start\" }}\n  ]\n}}\n"
        );
        std::fs::write(session_dir.join(format!("{sid}.json")), body).expect("session file");
    }

    #[test]
    fn a_bound_session_reads_its_container_host() {
        let dir = scratch("sanity");
        let sid = "ses-TEST00001";
        let record = crate::WorkspaceStore::new(&dir)
            .upsert(
                "",
                ExecutionHost::Container,
                WorkspaceKind::Selected,
                "C:/work/ws",
                crate::config::machine_id(&dir),
                true,
                1_700_000_000_000,
            )
            .expect("upsert");
        write_bound_session(&dir, sid, &record.id);
        assert_eq!(
            workspace_host_for(&dir, sid).expect("read").0,
            ExecutionHost::Container
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_failure_fails_closed_instead_of_downgrading_to_client() {
        let dir = scratch("corrupt");
        let sid = "ses-TEST00002";
        let record = crate::WorkspaceStore::new(&dir)
            .upsert(
                "",
                ExecutionHost::Container,
                WorkspaceKind::Selected,
                "C:/work/ws",
                crate::config::machine_id(&dir),
                true,
                1_700_000_000_000,
            )
            .expect("upsert");
        write_bound_session(&dir, sid, &record.id);
        // Break the store without SQL (the confinement rule keeps raw
        // statements inside the store and the ledger): the database
        // file stops being a database, so every read fails.
        std::fs::write(dir.join("openbutler.db"), b"not a database").expect("break the store");
        assert!(
            workspace_host_for(&dir, sid).is_err(),
            "a store failure must refuse, never fall back to the client host"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_vanished_workspace_record_fails_closed() {
        let dir = scratch("missing");
        let sid = "ses-TEST00003";
        write_bound_session(&dir, sid, "wsk-ZZZZZZZZZ");
        assert!(
            workspace_host_for(&dir, sid).is_err(),
            "a bound session whose record is gone must refuse"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No selection on an install that owns a sandbox: the agent starts
    /// on its own computer (the container), bound to the session's
    /// account - never on the client, because no workspace was chosen.
    #[test]
    fn a_session_without_a_workspace_starts_in_the_sandbox() {
        let dir = scratch("no-record-docker");
        let sid = "ses-TEST00004";
        crate::store::sessions::stamp_owner(&dir, sid, "usr-OWNER00001");
        std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n")
            .expect("settings");

        let (host, owner, _origin, _local_ok) =
            workspace_host_for(&dir, sid).expect("the sandbox default");
        assert_eq!(host, ExecutionHost::Container);
        assert_eq!(owner, "usr-OWNER00001");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No selection on an install without a container: there is no
    /// agent computer to fall back to, so the turn refuses until a
    /// workspace is picked (the owner's rule).
    #[test]
    fn a_session_without_a_workspace_on_a_sandboxless_install_refuses() {
        let dir = scratch("no-record-native");
        let sid = "ses-TEST00005";
        let error = workspace_host_for(&dir, sid).expect_err("no computer, no start");
        assert!(
            error.contains("pick a workspace"),
            "the fixed refusal sentence: {error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The account travels with the sandbox default; a session with no
    /// account stamp fails closed instead of guessing one.
    #[test]
    fn a_sandbox_default_without_an_account_fails_closed() {
        let dir = scratch("no-record-noowner");
        let sid = "ses-TEST00006";
        std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n")
            .expect("settings");

        assert!(
            workspace_host_for(&dir, sid).is_err(),
            "no account, no container: never a guessed owner"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scratch record from before the model change is not a
    /// workspace: it resolves exactly like no binding at all, so the
    /// stale rows on an existing install stop selecting the client.
    #[test]
    fn a_stale_scratch_record_resolves_to_the_sandbox_default() {
        let dir = scratch("stale-scratch");
        let sid = "ses-TEST00007";
        let record = crate::WorkspaceStore::new(&dir)
            .upsert(
                "",
                ExecutionHost::Client,
                WorkspaceKind::Scratch,
                "/tmp/opb/legacy",
                crate::config::machine_id(&dir),
                true,
                1_700_000_000_000,
            )
            .expect("upsert");
        write_bound_session(&dir, sid, &record.id);
        std::fs::write(dir.join("settings.yaml"), "daemon:\n  agentSandbox: true\n")
            .expect("settings");
        crate::store::sessions::stamp_owner(&dir, sid, "usr-OWNER00002");

        let (host, owner, _origin, _local_ok) =
            workspace_host_for(&dir, sid).expect("the stale record is inert");
        assert_eq!(host, ExecutionHost::Container);
        assert_eq!(owner, "usr-OWNER00002");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
