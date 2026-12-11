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
//!
//! Layout: `kernel/` owns the turn types and the loop phases;
//! `review/`, `approval/`, `question/`, `queue/`, `retry/`,
//! `compaction/`, `entry/` and `events/` are the loop's subdomains;
//! `door/` is the dispatch seam (the only sidecar-aware code);
//! `context/`, `prompt/`, `memory/` and `skills/` build the prompt.
//! Subdomains depend on kernel types and their own port traits,
//! never on siblings.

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
pub use kernel::{QueuedImage, TurnError, TurnReport, TurnRequest, TurnRunner};
pub use queue::QueueAction;

pub(crate) use kernel::{
    CollectedCall, DEFAULT_APPROVAL_TIMEOUT_SECONDS, DrainResult, MAX_TOOL_STEPS, PendingApproval,
    QueuedQuestion, Scheduler, SessionState,
};
