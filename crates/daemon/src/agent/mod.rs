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
//!   `providers`, `context`); the batch loop executes tools host-side
//!   between steps, while the visible queue and the approval API live
//!   in their own modules.

mod approval;
mod compact;
pub mod context;
mod entry;
pub mod events;
pub mod executor;
pub mod prompt;
pub mod providers;
mod question;
pub mod queue;
mod retry;

pub use executor::TurnExecutor;
pub use queue::QueueAction;

/// Every review call gets its own id: two reviews in one turn - a step and a
/// single call - would otherwise share one route, and an answer could land on
/// the wrong request.
static REVIEW_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The id of one review call.
fn review_id(session: &str) -> String {
    format!(
        "{session}-rv{}",
        REVIEW_SEQUENCE.fetch_add(1, Ordering::SeqCst)
    )
}

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use openbutler_protocol::SessionEntryMeta;
use openbutler_protocol::entry::{NoticeTone, SessionEntry, TurnOutcome, UserEntrySource};
use openbutler_protocol::session::{
    ExecutionHost, RunState, SessionView, ToolCallRequest, ToolChange, ToolData, ToolEffect,
    ToolNetwork, ToolOutbound, ToolReversible,
};
use openbutler_protocol::sidecar::SidecarEvent;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::ledger::{LedgerWriter, StepUsageReport, UsageInput, UsageTokens};
use crate::sidecar::{DoorError, Lane, SidecarDoor, sidecar_call};
use crate::state::{self, SaveOutcome, SessionRecord, StateError, save_session_with_baseline};
use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::format::format_tool_result;
use crate::tool_runtime::pipeline::{
    ApprovalOutcome, AskFuture, AskPort, GateDecision, GateReason, ToolCallContext, assess,
    proposal_failure, run_tool_call, stop_result, stopped_result,
};
use entry::{
    finish_reasoning_block, finish_user_entry, grow_assistant, grow_reasoning, push_notice,
    settle_tool_entry,
};
use events::PublishSnapshot;
use queue::{fill_queue, push_user_entry};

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

struct SessionState {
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
struct DrainResult {
    outcome: TurnOutcome,
    reply: String,
    calls: Vec<CollectedCall>,
    usage: Option<StepUsageReport>,
}

/// A model-requested tool call awaiting host execution.
struct CollectedCall {
    call_id: String,
    name: String,
    arguments: Value,
}

/// The refusal a bound session gets when its workspace record cannot be
/// read: the call never falls back to a less contained host.
const WORKSPACE_READ_FAILURE: &str = "The workspace record could not be read.";

/// No workspace was chosen and this install owns no sandbox: there is
/// no agent computer to start on, so the turn names what is missing
/// (the owner's rule: no selection, no client host).
const NO_WORKSPACE_SENTENCE: &str =
    "This session has no workspace; pick a workspace before working.";

/// The execution host for a session with no workspace selection: the
/// account's own sandbox on an install that owns one, a refusal
/// anywhere else - never the client, because nothing was chosen.
fn sandbox_default(
    data_root: &std::path::Path,
    session_id: &str,
) -> Result<(ExecutionHost, String, String, bool), String> {
    if !crate::sandbox::InstallShape::read(data_root).is_some_and(|shape| shape.has_container()) {
        return Err(NO_WORKSPACE_SENTENCE.to_owned());
    }
    let owner = crate::store::sessions::owner_of(data_root, session_id);
    if owner.is_empty() {
        return Err(NO_WORKSPACE_SENTENCE.to_owned());
    }
    // No record means no machine affinity: the empty origin keeps the
    // call on this daemon's own backend (route_origin's local branch).
    // Host is Container here, so routing never consults locality.
    Ok((ExecutionHost::Container, owner, String::new(), false))
}

/// The execution host bound to a session's workspace record — the
/// client default until a record exists (selection stamps one). From the
/// moment a session IS bound, a store failure or a vanished row answers
/// an error: the pipeline forbids container-to-client downgrades, and a
/// transient read error must not smuggle one past that gate.
fn workspace_host_for(
    data_root: &std::path::Path,
    session_id: &str,
) -> Result<(ExecutionHost, String, String, bool), String> {
    let Some(path) = crate::state::record_path(data_root, session_id) else {
        return sandbox_default(data_root, session_id);
    };
    let Some(view) = crate::state::read_session_view(&path, session_id) else {
        return sandbox_default(data_root, session_id);
    };
    let Some(workspace_id) = view.meta.workspace_id else {
        return sandbox_default(data_root, session_id);
    };
    let record = crate::store::workspaces::WorkspaceStore::new(data_root)
        .get(&workspace_id)
        .map_err(|_| WORKSPACE_READ_FAILURE.to_owned())?
        .ok_or_else(|| WORKSPACE_READ_FAILURE.to_owned())?;
    // A scratch record from before the model change is not a
    // workspace: the junk drawer never selects a host, so a stale
    // binding resolves exactly like no binding at all.
    if record.kind == openbutler_protocol::session::WorkspaceKind::Scratch {
        return sandbox_default(data_root, session_id);
    }
    // The owner travels with the host: the container backend names the
    // account's own sandbox from it (never a guess at call time). The
    // origin travels with both: the router picks the backend machine
    // from it (spec: remote client executor). Locality travels too:
    // the router's local branch needs the record's provenance.
    Ok((record.host, record.owner, record.origin, record.local_ok))
}

/// Whether an account is unrestricted for session visibility (the
/// machine identity or a `sessions.any` holder), resolved from the
/// account store once per turn context instead of per tool call:
/// the snapshot the session tools read. An unknown account or a
/// store failure answers restricted — fail closed.
fn account_is_unrestricted(data_root: &std::path::Path, account: &str) -> bool {
    if account.is_empty() {
        return true;
    }
    crate::auth::UserStore::new(data_root)
        .role_and_capabilities(account)
        .map(|(_, capabilities)| {
            capabilities
                .iter()
                .any(|key| key == openbutler_protocol::Capability::SessionsAny.as_str())
        })
        .unwrap_or(false)
}

impl TurnRunner {
    /// The execution host bound to this session's workspace record; the
    /// client default until a record exists (selection stamps one).
    fn workspace_binding(&self) -> Result<(ExecutionHost, String, String, bool), String> {
        workspace_host_for(&self.data_root, &self.session_id)
    }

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

    /// Waits out a retry backoff, waking early when the owner stops the
    /// run. Returns true when the stop arrived.
    async fn wait_or_stop(&self, total: Duration) -> bool {
        let deadline = Instant::now() + total;
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            tokio::time::sleep(left.min(Duration::from_millis(50))).await;
        }
    }

    /// The one notice a retry sequence owns: the first attempt appends it
    /// and each further attempt replaces that same line (the source's
    /// `retryNotice`), so a slow turn is one line, not one per second.
    fn upsert_retry_notice(
        &self,
        state: &mut SessionState,
        turn_id: &str,
        slot: Option<usize>,
        text: &str,
    ) -> usize {
        if let Some(index) = slot
            && let Some(SessionEntry::Notice {
                text: current,
                tone,
                ..
            }) = state.record.entries.get_mut(index)
        {
            *current = text.to_owned();
            *tone = Some(NoticeTone::Warn);
            state.dirty = true;
            return index;
        }
        push_notice(state, turn_id, text, Some(NoticeTone::Warn));
        state.record.entries.len().saturating_sub(1)
    }

    /// Runs one turn to settlement: the user entry lands and is saved
    /// before the model is asked, the stream maps into transcript entries,
    /// and the user entry is stamped `completed`/`cancelled`/`failed`.
    pub async fn send(&self, request: TurnRequest) -> Result<TurnReport, TurnError> {
        let mut state = self.state.lock().await;
        // Turn boundary: a queued model pick lands on the record before
        // anything of this turn is built — legacy `selectModel` adopting
        // the session's state; the admission save writes it to disk.
        if let Some(host) = self.host.upgrade()
            && let Some((provider_id, model_id)) = host.take_model_pick(&self.session_id)
        {
            state.record.meta.provider_id = provider_id;
            state.record.meta.model_id = model_id;
            state.dirty = true;
        }
        self.stop.store(false, Ordering::SeqCst);
        let turn_id = Uuid::new_v4().to_string();
        // The running turn is the admission current (steering
        // refusals compare against it) and the chat's workspace
        // binding feeds the refusal bypass. The guard clears both on
        // **every** way out of this function: an early `?` (a failed
        // admission save, a refused write) must not leave the runner
        // looking busy behind a turn that never existed.
        let _busy = BusyGuard::arm(self, &request, &turn_id);
        *self
            .session_workspace
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            state.record.meta.workspace_root.clone();
        push_user_entry(&mut state, &request, &turn_id);
        // Admission save: the message on disk before any provider call.
        self.save(&mut state)?;
        self.publish_now(&state, Some(&turn_id), None, true);

        let mut call = sidecar_call(&turn_id, &request.provider_key);
        call.provider.url = request.provider_url.clone();
        call.provider.api_key = request.provider_api_key.clone();
        call.model = request.model.clone();
        call.system = request.system.clone();

        // The batch loop: one door call per step, tools executed by the
        // host in between. The SDK's own loop stays off (the door runs
        // `stopWhen: isStepCount(1)`), so a step that ends in tool calls
        // needs a follow-up request carrying the paired messages.
        let tool_workspace = request
            .workspace_root
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                // No selection: the turn runs in the sandbox, so the
                // tools describe the container's root; a sandboxless
                // install gets no catalog at all (the branch below).
                if crate::sandbox::InstallShape::read(&self.data_root)
                    .is_some_and(|shape| shape.has_container())
                {
                    PathBuf::from(crate::sandbox::WORKSPACE_TARGET)
                } else {
                    self.data_root.clone()
                }
            });
        // The catalog the model sees (`sidecar_tool` shapes it with the
        // denotation suffix and the timeout field). Built once per turn
        // from the turn's workspace and shell — the batch loop resolves
        // names per call from the same catalog.
        //
        // No workspace and no container means the agent has no tools at
        // all: the natural absence, never a per-call refusal (owner
        // rule, 2026-12-10). The batch loop below then sees no calls;
        // a session that does have a context keeps the binding gate and
        // its fail-closed sentences for a broken record.
        let execution_context = request.workspace_root.is_some()
            || crate::sandbox::InstallShape::read(&self.data_root)
                .is_some_and(|shape| shape.has_container());
        call.tools = if execution_context {
            [
                "execute_command",
                "question",
                "file_read",
                "file_write",
                "file_edit",
                "glob",
                "grep",
                "session_list",
                "session_read",
                "session_search",
            ]
            .iter()
            .filter_map(|name| {
                native_definition(name, &tool_workspace, request.command_shell.as_deref())
            })
            .filter_map(|definition| crate::tool_runtime::catalog::sidecar_tool(&definition).ok())
            .collect()
        } else {
            Vec::new()
        };
        // One ledger row per model request (legacy `onStepUsage`): the
        // writer opens once per turn; a database that will not open means
        // no rows — the source's absent sink (`if (!sink) return`).
        let mut usage_ledger = LedgerWriter::open(&self.data_root).ok();
        let mut steps = 0usize;
        let (outcome, final_reply) = loop {
            steps += 1;
            // The prepareStep order (agent.ts L411/L426): steered
            // messages enter first, then the compaction boundary runs
            // — the previous tool batch settled, the next model
            // request not built. The guard releases so the boundary
            // (queued-forced or the automatic threshold check) can
            // take the state, and the request below reads whatever
            // conversation it leaves.
            self.admit_steered(&mut state, &turn_id, &request);
            let pending = self.take_pending_compaction();
            drop(state);
            self.compact_at_boundary(&request, pending).await;
            state = self.state.lock().await;
            let mut step_call = call.clone();
            step_call.messages = Value::Array(state.record.conversation.clone());
            let drained = self.drain(step_call, &mut state, &turn_id).await;
            // The accounting row lands before anyone reads the outcome —
            // the source fires `onStepFinish` while the step is still
            // being processed, failed steps included.
            if let (Some(writer), Some(report)) = (usage_ledger.as_mut(), drained.usage.as_ref()) {
                // The turn's step index is the source's stepCount inside
                // one streamText run (steps already counts this step).
                let mut report = report.clone();
                report.attempt = steps as i64;
                let input = UsageInput {
                    session_id: self.session_id.clone(),
                    event_id: None,
                    run_kind: "chat",
                    workspace_root: request.workspace_root.clone(),
                    provider_id: request.provider_key.clone(),
                    model_id: request.model.clone(),
                    prices: self.usage_prices(&request.provider_key, &request.model),
                    report,
                };
                if let Err(error) = writer.record_usage(&input.row()) {
                    eprintln!("Usage accounting failed: {error}");
                }
            }
            if drained.outcome != TurnOutcome::Completed {
                break (drained.outcome, drained.reply);
            }
            if drained.calls.is_empty() {
                // Legacy order: the final text lands first (L2474),
                // then the admission check reopens the run (L2489-2496)
                // — a queued steer starts a new request in this same
                // turn instead of completing it.
                if !drained.reply.is_empty() {
                    state.record.conversation.push(json!({
                        "role": "assistant",
                        "content": [{ "type": "text", "text": drained.reply }]
                    }));
                    state.dirty = true;
                }
                if self.admit_steered(&mut state, &turn_id, &request) == 0 {
                    break (TurnOutcome::Completed, String::new());
                }
                continue;
            }
            if steps >= MAX_TOOL_STEPS {
                push_notice(
                    &mut state,
                    &turn_id,
                    "The tool call loop exceeded its step limit; this run has stopped.",
                    Some(NoticeTone::Error),
                );
                break (TurnOutcome::Failed, drained.reply);
            }

            // This step's assistant message: streamed text (when any) and
            // the calls it asked for, in the SDK's own shapes.
            let mut content: Vec<Value> = Vec::new();
            if !drained.reply.is_empty() {
                content.push(json!({ "type": "text", "text": drained.reply }));
            }
            for tool_call in &drained.calls {
                content.push(json!({
                    "type": "tool-call",
                    "toolCallId": tool_call.call_id,
                    "toolName": tool_call.name,
                    "input": tool_call.arguments,
                }));
            }
            state
                .record
                .conversation
                .push(json!({ "role": "assistant", "content": content }));
            state.dirty = true;

            let (mut ledger, mut ledger_error) = match LedgerWriter::open(&self.data_root) {
                Ok(writer) => (Some(writer), None),
                Err(error) => (None, Some(error.to_string())),
            };
            let mut stopped = false;
            let mut unknown_error: Option<String> = None;
            // One review per step: the calls the prover cannot vouch for are
            // judged together, so the step pays for one decision and the
            // reviewer reads it as one intent. A call this pass cannot judge
            // keeps the per-call path below.
            let step_answers = self
                .review_step(&request, &state, &drained.calls, &tool_workspace)
                .await;
            // This install's machine id: same-machine workspaces stay
            // local, foreign origins route to their executor (spec:
            // remote client executor, faz8a task 5).
            let daemon_origin = crate::config::machine_id(&self.data_root);
            for (index, tool_call) in drained.calls.iter().enumerate() {
                let started_at = Utc::now().timestamp_millis();
                let (result, call_stopped) = if stopped {
                    // A prior decline refuses the rest of the batch (L237).
                    (stop_result(), false)
                } else if self.stop.load(Ordering::SeqCst) {
                    // The owner stopped the run: the calls the model queued
                    // after the interrupted one never start.
                    (stopped_result(), false)
                } else if let Some(error) = ledger_error.take() {
                    // Fail closed like the source's failed write-ahead: the
                    // run stops and the sentence names the failure.
                    (proposal_failure(&error), true)
                } else if let Some(definition) = native_definition(
                    &tool_call.name,
                    &tool_workspace,
                    request.command_shell.as_deref(),
                ) {
                    match self.workspace_binding() {
                        // A bound session whose record cannot be read fails
                        // closed: refuse before the proposal instead of
                        // running the call on a less contained host.
                        Err(message) => (json!({ "status": "error", "error": message }), false),
                        Ok((workspace_host, owner, origin, local_ok)) => {
                            match ToolCallContext::with_ask(
                                tool_call.arguments.clone(),
                                request.approval_mode,
                                tool_workspace.clone(),
                                workspace_host,
                                crate::config::session_scratch_root(&owner, &self.session_id),
                                self.data_root.clone(),
                                self.session_id.clone(),
                                request.command_shell.clone(),
                                Some(Arc::new(self.ask_channel())),
                            ) {
                                // Invalid host metadata fails before the proposal —
                                // no ledger row, the pair still lands (timeout.ts).
                                Err(message) => {
                                    (json!({ "status": "error", "error": message }), false)
                                }
                                Ok(context) => {
                                    // A stop pressed during the run reaches the tool:
                                    // a blocking command reads this flag and unwinds.
                                    let context = context.with_stop(Some(Arc::clone(&self.stop)));
                                    // The account the session belongs to: the
                                    // container backend names this account's
                                    // sandbox from it.
                                    let context = context
                                        .with_account(owner.clone())
                                        .with_sessions_unrestricted(account_is_unrestricted(
                                            &self.data_root,
                                            &owner,
                                        ));
                                    // The machine this workspace lives on: the
                                    // router picks local versus remote from it,
                                    // and only on the record's locality fact.
                                    let context =
                                        context.with_origin(origin).with_local_ok(local_ok);
                                    // The outside whitelist rides the call from the
                                    // turn's settings copy (the exception list for
                                    // the outside layer - it never carries the
                                    // boundary, the scope still decides first).
                                    let context = {
                                        let host = self.host.upgrade();
                                        let guard = host.as_ref().map(|host| host.settings());
                                        let paths = guard
                                            .as_ref()
                                            .and_then(|guard| guard.as_ref())
                                            .and_then(|loaded| loaded.store.trusted_paths.clone());
                                        match paths {
                                            Some(paths) => context.with_trusted_paths(paths),
                                            None => context,
                                        }
                                    };
                                    // The state set is never approvable: refuse
                                    // before the proposal, the same
                                    // fail-before-the-pair shape as invalid host
                                    // metadata (no ledger row, no prompt). A
                                    // remote workspace classifies through its
                                    // origin first; an origin that never answers
                                    // fails here with the pinned sentence.
                                    match crate::tool_runtime::pipeline::assess_routed(
                                        &definition,
                                        &context,
                                        &daemon_origin,
                                    )
                                    .await
                                    {
                                        Err(failure) => (
                                            json!({ "status": "error", "error": failure.to_string() }),
                                            false,
                                        ),
                                        Ok(GateDecision::Refused { message }) => {
                                            (json!({ "status": "error", "error": message }), false)
                                        }
                                        Ok(decision) => {
                                            let approval = match decision {
                                                GateDecision::AutoApproved => {
                                                    ApprovalOutcome::Approved
                                                }
                                                // The outer arm already took `Refused`;
                                                // this one exists for exhaustiveness, and
                                                // a decline is the safe fallback - the
                                                // call does not run.
                                                GateDecision::Refused { .. } => {
                                                    ApprovalOutcome::Declined
                                                }
                                                GateDecision::NeedsApproval { gate_reason } => {
                                                    // auto-review could not prove this call safe: ask the
                                                    // reviewer. No reviewer, no answer, or an escalation
                                                    // falls through to the owner - never to a silent allow.
                                                    let fingerprint =
                                                        crate::auto_review::approvals::fingerprint(
                                                            definition.name,
                                                            &context.input,
                                                            &context
                                                                .workspace_root
                                                                .display()
                                                                .to_string(),
                                                        );
                                                    // `approve` is a retry, not a standing yes: the
                                                    // marker is taken here and gone next time.
                                                    let reviewed = if gate_reason
                                                        == GateReason::ManualReview
                                                    {
                                                        if crate::auto_review::approvals::consume_approval(
                                                &self.data_root,
                                                &fingerprint,
                                                &context.account_id,
                                            ) {
                                                Some(crate::auto_review::reviewer::Answer::Allow)
                                            } else if let Some(answer) =
                                                step_answers.get(index).and_then(Option::as_ref)
                                            {
                                                Some(answer.clone())
                                            } else {
                                                self.review_action(
                                                    &request,
                                                    &state,
                                                    &definition,
                                                    &context,
                                                    &fingerprint,
                                                )
                                                .await
                                            }
                                                    } else {
                                                        None
                                                    };
                                                    match reviewed {
                                            Some(crate::auto_review::reviewer::Answer::Allow) => {
                                                ApprovalOutcome::Approved
                                            }
                                            Some(crate::auto_review::reviewer::Answer::Deny {
                                                reason,
                                            }) => {
                                                let input_preview: String = context
                                                    .input
                                                    .to_string()
                                                    .chars()
                                                    .take(200)
                                                    .collect();
                                                let _ =
                                                    crate::auto_review::approvals::record_denial(
                                                        &self.data_root,
                                                        crate::auto_review::approvals::Denial {
                                                            fingerprint: fingerprint.clone(),
                                                            tool: definition.name.to_owned(),
                                                            input_preview,
                                                            workspace: context
                                                                .workspace_root
                                                                .display()
                                                                .to_string(),
                                                            reason: reason.clone(),
                                                            denied_at_ms: Utc::now()
                                                                .timestamp_millis(),
                                                            user_id: context
                                                                .account_id
                                                                .clone(),
                                                        },
                                                    );
                                                push_notice(
                                                    &mut state,
                                                    &turn_id,
                                                    &format!(
                                                        "Auto-review denied this action: {reason}"
                                                    ),
                                                    Some(NoticeTone::Warn),
                                                );
                                                ApprovalOutcome::AutoReviewDenied { reason }
                                            }
                                            Some(
                                                crate::auto_review::reviewer::Answer::Escalate,
                                            )
                                            | None => {
                                                let queue_request = ToolCallRequest {
                                                    request_id: tool_call.call_id.clone(),
                                                    provider_id: request.provider_key.clone(),
                                                    name: tool_call.name.clone(),
                                                    title: None,
                                                    input: tool_call
                                                        .arguments
                                                        .as_object()
                                                        .cloned()
                                                        .unwrap_or_default(),
                                                    effect: serde_json::from_str(
                                                        definition.effect_json,
                                                    )
                                                    .unwrap_or(ToolEffect {
                                                        change: ToolChange::Unknown,
                                                        data: ToolData::Unknown,
                                                        network: ToolNetwork::Unknown,
                                                        reversible: ToolReversible::Unknown,
                                                        outbound: ToolOutbound::Unknown,
                                                    }),
                                                    timeout_seconds: Some(context.timeout_seconds),
                                                    gate_reason: Some(
                                                        gate_reason.as_str().to_owned(),
                                                    ),
                                                };
                                                let outcome = self
                                                    .request_manual_approval(
                                                        &mut state,
                                                        &turn_id,
                                                        queue_request,
                                                        gate_reason.as_str(),
                                                        request.approval_timeout_seconds.unwrap_or(
                                                            DEFAULT_APPROVAL_TIMEOUT_SECONDS,
                                                        ),
                                                    )
                                                    .await;
                                                if let ApprovalOutcome::TimedOut { seconds } =
                                                    outcome
                                                {
                                                    push_notice(
                                                        &mut state,
                                                        &turn_id,
                                                        &format!(
                                                            "No approval decision within {seconds} seconds; the action was not run."
                                                        ),
                                                        Some(NoticeTone::Warn),
                                                    );
                                                }
                                                outcome
                                            }
                                        }
                                                }
                                            };
                                            match ledger.as_mut() {
                                                None => (
                                                    proposal_failure(
                                                        "openbutler.db is unavailable",
                                                    ),
                                                    true,
                                                ),
                                                Some(writer) => {
                                                    let pending = run_tool_call(
                                                        &definition,
                                                        &context,
                                                        &tool_call.call_id,
                                                        None,
                                                        approval,
                                                        writer,
                                                    );
                                                    tokio::pin!(pending);
                                                    // The tool may queue a question while the
                                                    // turn holds `state`; the roster publish
                                                    // rides this select — a re-entrant call
                                                    // would deadlock on the state lock.
                                                    let call_outcome = loop {
                                                        tokio::select! {
                                                            biased;
                                                            outcome = &mut pending => break outcome,
                                                            _ = self.publish_notify.notified() => {
                                                                self.publish_now(&state, Some(&turn_id), None, true);
                                                            }
                                                        }
                                                    };
                                                    (call_outcome.result, call_outcome.run_stopped)
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let message = format!("Unknown tool: {}.", tool_call.name);
                    unknown_error = Some(message.clone());
                    (json!({ "status": "error", "error": message }), false)
                };
                if call_stopped {
                    stopped = true;
                }

                // The pair lands for every call — denial included — so the
                // next request is valid whatever happened (appendResponse).
                state.record.conversation.push(json!({
                    "role": "tool",
                    "content": [{
                        "type": "tool-result",
                        "toolCallId": tool_call.call_id,
                        "toolName": tool_call.name,
                        // ai v7's ModelMessage shape: the SDK reads
                        // `output.type` while converting (downloadAssets,
                        // ai/dist/index.js:1718); a bare `result` throws
                        // `Cannot read properties of undefined`.
                        "output": { "type": "json", "value": result.clone() },
                    }],
                }));
                let (_, text) = format_tool_result(&tool_call.name, &result);
                let text = if text.is_empty() {
                    "No output".to_owned()
                } else {
                    text
                };
                settle_tool_entry(
                    &mut state,
                    &turn_id,
                    &tool_call.name,
                    &tool_call.arguments,
                    &text,
                    started_at,
                    Utc::now().timestamp_millis() - started_at,
                );
                state.dirty = true;
            }
            // Persist the pairs before the next request — the admission
            // save's twin (a crash must not orphan a tool message).
            let _ = self.save(&mut state);
            // A stop that landed during the batch ends the turn here: the
            // pair above already names the interruption, so the next turn
            // reads a stopped command, not a finished one.
            if self.stop.swap(false, Ordering::SeqCst) {
                push_notice(&mut state, &turn_id, "Run cancelled.", None);
                break (TurnOutcome::Cancelled, drained.reply);
            }
            if stopped {
                push_notice(
                    &mut state,
                    &turn_id,
                    "The tool call was denied; this run has stopped.",
                    Some(NoticeTone::Warn),
                );
                break (TurnOutcome::Completed, drained.reply);
            }
            if let Some(message) = unknown_error {
                // An unknown name is an authored failure (no source
                // counterpart): the model asked for something the catalog
                // never sent, so the run cannot continue productively.
                push_notice(&mut state, &turn_id, &message, Some(NoticeTone::Error));
                break (TurnOutcome::Failed, drained.reply);
            }
        };

        finish_user_entry(&mut state.record, &turn_id, outcome);
        if outcome == TurnOutcome::Completed && !final_reply.is_empty() {
            state.record.conversation.push(json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": final_reply }]
            }));
        }
        state.dirty = true;
        self.save(&mut state)?;
        // The turn is over: the roster learns `busy: false` with the
        // settled record (the outcome stamp, the final assistant text).
        self.publish_now(&state, Some(&turn_id), None, false);

        Ok(TurnReport { turn_id, outcome })
    }

    /// One review per step: every call the prover cannot vouch for is judged in
    /// a single request, so the reviewer reads the step as one intent and the
    /// host pays for one decision instead of one per call.
    ///
    /// A single such call keeps the cheaper one-call prompt, and anything this
    /// pass cannot judge leaves `None` for the loop's per-call path.
    async fn review_step(
        &self,
        request: &TurnRequest,
        state: &SessionState,
        calls: &[CollectedCall],
        workspace: &Path,
    ) -> Vec<Option<crate::auto_review::reviewer::Answer>> {
        let mut answers: Vec<Option<crate::auto_review::reviewer::Answer>> =
            vec![None; calls.len()];
        let Some(host) = self.host.upgrade() else {
            return answers;
        };
        // Abort means abort: a stopped run asks nobody, so no review is spent.
        if self.stop.load(Ordering::SeqCst) {
            return answers;
        }
        let mut pending: Vec<(
            usize,
            crate::tool_runtime::pipeline::ToolDefinition,
            ToolCallContext,
            String,
        )> = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            let Some(definition) =
                native_definition(&call.name, workspace, request.command_shell.as_deref())
            else {
                continue;
            };
            let Ok((workspace_host, owner, origin, local_ok)) = self.workspace_binding() else {
                // Fail closed: a bound session whose record cannot be
                // read gets no auto-review probe on a guessed host.
                continue;
            };
            let Ok(context) = ToolCallContext::with_ask(
                call.arguments.clone(),
                request.approval_mode,
                workspace.to_path_buf(),
                workspace_host,
                crate::config::session_scratch_root(&owner, &self.session_id),
                self.data_root.clone(),
                self.session_id.clone(),
                request.command_shell.clone(),
                Some(Arc::new(self.ask_channel())),
            ) else {
                continue;
            };
            let context = context.with_stop(Some(Arc::clone(&self.stop)));
            let context = context
                .with_account(owner.clone())
                .with_sessions_unrestricted(account_is_unrestricted(&self.data_root, &owner))
                .with_origin(origin)
                .with_local_ok(local_ok);
            let GateDecision::NeedsApproval { gate_reason } = assess(&definition, &context) else {
                continue;
            };
            if gate_reason != GateReason::ManualReview {
                continue;
            }
            let fingerprint = crate::auto_review::approvals::fingerprint(
                definition.name,
                &context.input,
                &context.workspace_root.display().to_string(),
            );
            // The loop lifts a waiting marker exactly once; a call carrying one
            // is not reviewed again here.
            if crate::auto_review::approvals::has_approval(
                &self.data_root,
                &fingerprint,
                &context.account_id,
            ) {
                continue;
            }
            if let Some(answer) = host.review_cache().get(&context.account_id, &fingerprint) {
                answers[index] = Some(answer);
                continue;
            }
            pending.push((index, definition, context, fingerprint));
        }
        if pending.is_empty() {
            return answers;
        }
        if pending.len() == 1 {
            // A one-element vector cannot fail here, and the crate forbids
            // expect: the shape carries the same guarantee.
            let popped = pending.pop();
            let (index, definition, context, fingerprint) = match popped {
                Some(item) => item,
                None => return answers,
            };
            answers[index] = self
                .review_action(request, state, &definition, &context, &fingerprint)
                .await;
            return answers;
        }
        // The stop may have landed while the contexts were built.
        if self.stop.load(Ordering::SeqCst) {
            return answers;
        }
        let step = self
            .review_step_call(request, state, &pending, "review")
            .await;
        if let Some(step) = step {
            for ((index, _, context, fingerprint), answer) in pending.iter().zip(step) {
                host.review_cache()
                    .put(&context.account_id, fingerprint, answer.clone());
                answers[*index] = Some(answer);
            }
        }
        answers
    }

    /// The one request a multi-call step spends: settings pick the model and
    /// the budget, the door answers one decision per call.
    async fn review_step_call(
        &self,
        request: &TurnRequest,
        state: &SessionState,
        pending: &[(
            usize,
            crate::tool_runtime::pipeline::ToolDefinition,
            ToolCallContext,
            String,
        )],
        role: &str,
    ) -> Option<Vec<crate::auto_review::reviewer::Answer>> {
        let host = self.host.upgrade()?;
        let (model, timeout) = {
            let guard = host.settings();
            let loaded = guard.as_ref()?;
            let choice = crate::default_model::resolve_role_model(
                &loaded.store,
                host.catalog().as_deref(),
                &[],
                role,
            );
            let model = match choice {
                Some(choice) if choice.provider_id == request.provider_key => choice.model_id,
                _ => request.model.clone(),
            };
            let timeout = loaded
                .store
                .auto_review_timeout_seconds
                .unwrap_or(30)
                .clamp(5, 600);
            (model, Duration::from_secs(timeout))
        };
        let transcript = crate::auto_review::reviewer::transcript(&state.record.conversation);
        let gap = transcript["dropped"].as_u64().unwrap_or(0) > 0;
        let entries: Vec<Value> = pending
            .iter()
            .enumerate()
            .map(|(position, (_, definition, context, _))| {
                let effect: Value =
                    serde_json::from_str(definition.effect_json).unwrap_or(Value::Null);
                crate::auto_review::reviewer::call_entry(
                    position,
                    definition.name,
                    &context.input,
                    &effect,
                    &context.workspace_root.display().to_string(),
                )
            })
            .collect();
        let document = crate::auto_review::reviewer::step_document(entries, gap, transcript);
        let count = pending.len();
        let call = crate::auto_review::request::step_call(
            crate::auto_review::request::ReviewCall {
                id: review_id(&self.session_id),
                provider: openbutler_protocol::sidecar::SidecarProvider {
                    key: request.provider_key.clone(),
                    url: request.provider_url.clone(),
                    api_key: request.provider_api_key.clone(),
                },
                model,
                messages: json!([{ "role": "user", "content": document.to_string() }]),
                max_output_tokens: Some((256 * count as u64).min(2048)),
            },
            count,
        );
        Some(
            crate::auto_review::reviewer::ask_step(
                &self.door,
                call,
                timeout,
                count,
                Some(self.stop_watch.subscribe()),
                gap,
            )
            .await,
        )
    }

    /// auto-review's judge: one structured decision before the owner is asked.
    ///
    /// `None` means "ask the owner" - no reviewer configured, a door that will
    /// not take the call, a timeout, or an answer that chose to escalate. The
    /// review rides the turn's own provider because that key is already in
    /// hand; a `review` role bound to another provider falls back to the turn's
    /// model (divergence recorded in the CHANGELOG).
    async fn review_action(
        &self,
        request: &TurnRequest,
        state: &SessionState,
        definition: &crate::tool_runtime::pipeline::ToolDefinition,
        context: &ToolCallContext,
        fingerprint: &str,
    ) -> Option<crate::auto_review::reviewer::Answer> {
        let host = self.host.upgrade()?;
        // The same call, asked twice by the same account, is answered
        // once: only an identical fingerprint under the same owner is
        // reused, and an escalation is never cached.
        if let Some(answer) = host.review_cache().get(&context.account_id, fingerprint) {
            return Some(answer);
        }
        let (model, timeout) = {
            let guard = host.settings();
            let loaded = guard.as_ref()?;
            let choice = crate::default_model::resolve_role_model(
                &loaded.store,
                host.catalog().as_deref(),
                &[],
                "review",
            );
            let model = match choice {
                Some(choice) if choice.provider_id == request.provider_key => choice.model_id,
                _ => request.model.clone(),
            };
            let timeout = loaded
                .store
                .auto_review_timeout_seconds
                .unwrap_or(30)
                .clamp(5, 600);
            (model, std::time::Duration::from_secs(timeout))
        };
        let effect: Value = serde_json::from_str(definition.effect_json).unwrap_or(Value::Null);
        let transcript = crate::auto_review::reviewer::transcript(&state.record.conversation);
        let gap = transcript["dropped"].as_u64().unwrap_or(0) > 0;
        let document = crate::auto_review::reviewer::document(
            definition.name,
            &context.input,
            &effect,
            &context.workspace_root.display().to_string(),
            gap,
            transcript,
        );
        let call = crate::auto_review::request::call(crate::auto_review::request::ReviewCall {
            id: review_id(&context.session_id),
            provider: openbutler_protocol::sidecar::SidecarProvider {
                key: request.provider_key.clone(),
                url: request.provider_url.clone(),
                api_key: request.provider_api_key.clone(),
            },
            model,
            messages: serde_json::json!([{ "role": "user", "content": document.to_string() }]),
            max_output_tokens: Some(256),
        });
        let answer = crate::auto_review::reviewer::ask(
            &self.door,
            call,
            timeout,
            Some(self.stop_watch.subscribe()),
            gap,
        )
        .await;
        host.review_cache()
            .put(&context.account_id, fingerprint, answer.clone());
        Some(answer)
    }

    /// Drains one door stream into the transcript: the step's outcome,
    /// its streamed reply, and the tool calls collected for the host to
    /// execute between steps.
    async fn drain(
        &self,
        call: openbutler_protocol::sidecar::SidecarCall,
        state: &mut SessionState,
        turn_id: &str,
    ) -> DrainResult {
        // When the provider call began — the source resets this in
        // `prepareStep`, so the row's duration covers the request.
        let started_at_ms = Utc::now().timestamp_millis();
        // Retry state: the source's backoff applies while nothing has
        // reached the transcript, so a retried step can never duplicate
        // output. `retry_slot` is the one notice line the sequence owns.
        let mut retry_attempt = 0usize;
        let mut retry_slot: Option<usize> = None;
        let mut stream = loop {
            match self.door.call(Lane::Interactive, call.clone()).await {
                Ok(stream) => break stream,
                Err(DoorError::Cancelled) => {
                    push_notice(state, turn_id, "Run cancelled.", None);
                    return DrainResult {
                        outcome: TurnOutcome::Cancelled,
                        reply: String::new(),
                        calls: Vec::new(),
                        usage: None,
                    };
                }
                Err(error) => {
                    let wait = self
                        .retry_delays
                        .get(retry_attempt)
                        .copied()
                        .filter(|_| retry::door_is_retryable(&error));
                    let Some(wait_ms) = wait else {
                        push_notice(state, turn_id, &error.to_string(), Some(NoticeTone::Error));
                        return DrainResult {
                            outcome: TurnOutcome::Failed,
                            reply: String::new(),
                            calls: Vec::new(),
                            usage: None,
                        };
                    };
                    let text =
                        retry::notice_text(retry_attempt, self.retry_delays.len(), wait_ms, None);
                    retry_slot = Some(self.upsert_retry_notice(state, turn_id, retry_slot, &text));
                    retry_attempt += 1;
                    if self.wait_or_stop(Duration::from_millis(wait_ms)).await {
                        push_notice(state, turn_id, "Run cancelled.", None);
                        return DrainResult {
                            outcome: TurnOutcome::Cancelled,
                            reply: String::new(),
                            calls: Vec::new(),
                            usage: None,
                        };
                    }
                }
            }
        };

        // Bookkeeping mirrors the legacy streamed-entry handles: the index
        // of the entry each stream grows, and when the thinking block
        // started (its duration is stamped when the block ends).
        let mut assistant_index: Option<usize> = None;
        let mut reasoning_index: Option<usize> = None;
        let mut reasoning_started_at: Option<i64> = None;
        let mut reply = String::new();
        let mut run_error: Option<String> = None;
        let mut cancelled = false;
        let mut calls: Vec<CollectedCall> = Vec::new();
        // Accounting: one row per finished step (legacy `onStepUsage`).
        let mut usage_tokens: Option<UsageTokens> = None;
        let mut usage_raw: Option<Value> = None;
        let mut provider_metadata: Option<Value> = None;
        let mut response_id: Option<String> = None;
        let mut finish_seen = false;
        let mut finish_reason: Option<String> = None;

        let mut persist = tokio::time::interval(Duration::from_secs(1));
        persist.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut stop_poll = tokio::time::interval(Duration::from_millis(50));
        stop_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                item = stream.next() => match item {
                    None => break,
                    Some(Ok(event)) => match event {
                        SidecarEvent::TextDelta { delta, .. } => {
                            // Assistant text ends the thinking block first —
                            // its duration is stamped at the block end.
                            finish_reasoning_block(
                                state,
                                &mut reasoning_index,
                                &mut reasoning_started_at,
                            );
                            grow_assistant(
                                state,
                                &mut assistant_index,
                                &delta,
                                turn_id,
                                &mut reply,
                            );
                            self.publish_now(state, Some(turn_id), assistant_index, true);
                        }
                        SidecarEvent::ReasoningDelta { delta, .. } => {
                            // A signature-only delta (empty text) is not
                            // transcript content; signatures travel back to
                            // the provider with the message, not the row.
                            if delta.is_empty() {
                                continue;
                            }
                            grow_reasoning(
                                state,
                                &mut reasoning_index,
                                &mut reasoning_started_at,
                                &mut assistant_index,
                                &delta,
                                Some(turn_id),
                                None,
                            );
                            self.publish_now(state, Some(turn_id), assistant_index, true);
                        }
                        SidecarEvent::ToolCall {
                            name,
                            arguments,
                            call_id,
                            ..
                        } => {
                            finish_reasoning_block(
                                state,
                                &mut reasoning_index,
                                &mut reasoning_started_at,
                            );
                            calls.push(CollectedCall {
                                call_id: call_id
                                    .filter(|id| !id.is_empty())
                                    .unwrap_or_else(|| Uuid::new_v4().to_string()),
                                name,
                                arguments,
                            });
                            self.publish_now(state, Some(turn_id), assistant_index, true);
                        }
                        SidecarEvent::Usage {
                            prompt_tokens,
                            completion_tokens,
                            reasoning_tokens,
                            total_tokens,
                            no_cache_tokens,
                            cache_read_tokens,
                            cache_write_tokens,
                            text_tokens,
                            raw,
                            ..
                        } => {
                            usage_raw = raw;
                            usage_tokens = Some(UsageTokens {
                                input_tokens: prompt_tokens.map(|value| value as i64),
                                output_tokens: completion_tokens.map(|value| value as i64),
                                reasoning_tokens: reasoning_tokens.map(|value| value as i64),
                                total_tokens: total_tokens.map(|value| value as i64),
                                no_cache_tokens: no_cache_tokens.map(|value| value as i64),
                                cache_read_tokens: cache_read_tokens.map(|value| value as i64),
                                cache_write_tokens: cache_write_tokens.map(|value| value as i64),
                                text_tokens: text_tokens.map(|value| value as i64),
                            });
                        }
                        SidecarEvent::Finish {
                            finish_reason: reason,
                            provider_metadata: metadata,
                            response_id: response,
                            ..
                        } => {
                            finish_seen = true;
                            finish_reason = reason;
                            provider_metadata = metadata;
                            response_id = response;
                            break;
                        }
                        SidecarEvent::Error {
                            status,
                            retryable,
                            message,
                            ..
                        } => {
                            // Nothing has reached the transcript yet, so a
                            // retryable provider failure restarts the step
                            // (retry.ts); once output exists a retry would
                            // duplicate it.
                            let untouched = assistant_index.is_none()
                                && reasoning_index.is_none()
                                && calls.is_empty()
                                && !finish_seen;
                            let wait = self
                                .retry_delays
                                .get(retry_attempt)
                                .copied()
                                .filter(|_| untouched && retry::is_retryable(status, retryable));
                            if let Some(wait_ms) = wait {
                                let text = retry::notice_text(
                                    retry_attempt,
                                    self.retry_delays.len(),
                                    wait_ms,
                                    status,
                                );
                                retry_slot = Some(self.upsert_retry_notice(
                                    state,
                                    turn_id,
                                    retry_slot,
                                    &text,
                                ));
                                retry_attempt += 1;
                                if self.wait_or_stop(Duration::from_millis(wait_ms)).await {
                                    cancelled = true;
                                    break;
                                }
                                let mut next = call.clone();
                                next.id = retry::retry_call_id(&call.id, retry_attempt);
                                match self.door.call(Lane::Interactive, next).await {
                                    Ok(next) => {
                                        stream = next;
                                        continue;
                                    }
                                    Err(error) => {
                                        run_error = Some(error.to_string());
                                        break;
                                    }
                                }
                            }
                            // The taxonomy always carries a message in
                            // practice; the fallback text is authored here
                            // (not ported) for the impossible empty case.
                            run_error = Some(
                                message.filter(|value| !value.is_empty()).unwrap_or_else(|| {
                                    "The model call failed.".to_owned()
                                }),
                            );
                            break;
                        }
                        SidecarEvent::Ready { .. } => {}
                        // A chat step never answers with a structured object;
                        // the review calls read theirs on their own path.
                        SidecarEvent::Object { .. } => {}
                    },
                    Some(Err(DoorError::Cancelled)) => {
                        cancelled = true;
                        break;
                    }
                    Some(Err(error)) => {
                        run_error = Some(error.to_string());
                        break;
                    }
                },
                _ = persist.tick() => {
                    if state.dirty {
                        // Best effort mid-stream: a failed periodic save must
                        // not end the turn (legacy sets sessionSaveError and
                        // reschedules instead).
                        let _ = self.save(state);
                    }
                }
                _ = stop_poll.tick() => {
                    if self.stop.swap(false, Ordering::SeqCst) {
                        stream.cancel().await;
                    }
                }
            }
        }

        // The thinking block may end at the stream's end (no later token).
        finish_reasoning_block(state, &mut reasoning_index, &mut reasoning_started_at);

        // One ledger row per finished step (legacy `onStepUsage`): a
        // cancelled run has no provider outcome to account for, and a
        // stream that reported neither a finish nor a structured error
        // produced no step result.
        let usage = if (finish_seen || run_error.is_some()) && !cancelled {
            let status = if finish_seen && finish_reason.as_deref() != Some("error") {
                "ok"
            } else {
                "error"
            };
            Some(StepUsageReport {
                started_at_ms,
                ended_at_ms: Utc::now().timestamp_millis(),
                // The caller replaces this with the turn's step index —
                // the source's stepCount inside one streamText run.
                attempt: 1,
                status,
                tokens: usage_tokens.unwrap_or_default(),
                usage_raw,
                provider_metadata,
                response_id,
            })
        } else {
            None
        };

        let outcome = if cancelled {
            push_notice(state, turn_id, "Run cancelled.", None);
            TurnOutcome::Cancelled
        } else if let Some(error) = run_error {
            push_notice(state, turn_id, &error, Some(NoticeTone::Error));
            TurnOutcome::Failed
        } else {
            TurnOutcome::Completed
        };
        // The step's notices and outcome land in one publish; the stream
        // is over, so nothing carries a streaming index any more.
        self.publish_now(state, Some(turn_id), None, true);
        DrainResult {
            outcome,
            reply,
            calls,
            usage,
        }
    }

    fn save(&self, state: &mut SessionState) -> Result<(), TurnError> {
        match save_session_with_baseline(
            &self.data_root,
            &state.baseline,
            &mut state.record,
            false,
        )? {
            SaveOutcome::Written(_) => {
                state.baseline = state.record.clone();
                state.dirty = false;
                Ok(())
            }
            SaveOutcome::Skipped => Ok(()),
        }
    }

    /// Publishes the current state to the roster (c3): the first call
    /// seeds `last_published`, later calls fan out the diff. The runtime
    /// view comes from the host; until one is set (boot edge) there is
    /// no legal frame to send, so the publish is skipped, not faked.
    fn publish_now(
        &self,
        state: &SessionState,
        turn_id: Option<&str>,
        streaming_index: Option<usize>,
        busy: bool,
    ) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let Some(runtime) = host.runtime_view(&self.session_id) else {
            return;
        };
        // What the roster shows about the queue: the live request, if
        // one waits (legacy `pendingApproval`/`pendingApprovalId`).
        let queued = self
            .approval
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next = PublishSnapshot {
            session: SessionView {
                meta: state.record.meta.clone(),
                entries: state.record.entries.clone(),
            },
            run: RunState {
                busy,
                running_turn_id: turn_id.map(str::to_owned),
                pending_approval: queued.as_ref().map(|pending| pending.request.clone()),
                pending_approval_id: queued.as_ref().map(|pending| pending.request_id.clone()),
                pending_question: self
                    .question
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_ref()
                    .map(|pending| openbutler_protocol::session::PendingQuestion {
                        id: pending.question_id.clone(),
                        question: pending.text.clone(),
                        options: pending.options.clone(),
                    }),
                queued_message_count: 0,
                first_queued_message: None,
                queued_messages: Vec::new(),
                session_save_error: None,
                streaming_assistant_index: streaming_index.map(|index| index as i64),
            },
        };
        fill_queue(&mut next.run, &self.scheduler);
        drop(queued);
        let _publishing = self
            .publish_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut last = self
            .last_published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = last.as_ref();
        host.fanout()
            .publish_next(&self.session_id, previous, &next, &runtime);
        *last = Some(next);
    }
}

/// Arms the admission markers for one turn and clears them on drop.
///
/// The clear used to be written at the end of `send` only, so any early
/// `?` in between — the admission save is the first candidate — left the
/// runner looking busy behind a turn that never ran: `session.queue` would
/// accept steered messages nothing would drain, and a queued compaction
/// would wait forever.
struct BusyGuard<'a> {
    runner: &'a TurnRunner,
}

impl<'a> BusyGuard<'a> {
    fn arm(runner: &'a TurnRunner, request: &TurnRequest, turn_id: &str) -> Self {
        *runner
            .active_current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.clone());
        *runner
            .active_turn_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(turn_id.to_owned());
        Self { runner }
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        *self
            .runner
            .active_current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .runner
            .active_turn_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

#[cfg(test)]
mod review_id_tests {
    use super::review_id;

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
    use super::workspace_host_for;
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
        use crate::sandbox::InstallShape;
        let dir = scratch("no-record-docker");
        let sid = "ses-TEST00004";
        crate::store::sessions::stamp_owner(&dir, sid, "usr-OWNER00001");
        InstallShape::DOCKER.write(&dir).expect("marker");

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
        use crate::sandbox::InstallShape;
        let dir = scratch("no-record-noowner");
        let sid = "ses-TEST00006";
        InstallShape::DOCKER.write(&dir).expect("marker");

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
        use crate::sandbox::InstallShape;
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
        InstallShape::DOCKER.write(&dir).expect("marker");
        crate::store::sessions::stamp_owner(&dir, sid, "usr-OWNER00002");

        let (host, owner, _origin, _local_ok) =
            workspace_host_for(&dir, sid).expect("the stale record is inert");
        assert_eq!(host, ExecutionHost::Container);
        assert_eq!(owner, "usr-OWNER00002");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
