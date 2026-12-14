//! `compact()` (legacy `agent-session.ts` L2737-2856): the session
//! hooks around the engine — busy deferral, the running row, the
//! archive swap, and the refusal notices. The engine owns the budget
//! arithmetic and the stream; this module owns the transcript.
//!
//! Two source facts shape the code: the row lands from the first
//! moment the stream can begin (the reader sees "compacting" instead
//! of a silent pause), and every refusal is a notice with its exact
//! fix — never a dead end.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde_json::Value;

use openbutler_protocol::SessionEntryMeta;
use openbutler_protocol::entry::{CompactionStatus, EntryInternal, NoticeTone, SessionEntry};
use openbutler_protocol::sidecar::SidecarProvider;

use super::context::{build_turn_system, compaction_budget, resolve_turn_context};
use super::entry::{
    finish_reasoning_block, grow_compaction_text, grow_reasoning, push_scoped_notice,
};
use super::{SessionState, TurnRequest, TurnRunner};
use crate::compaction::{
    CompactOutcome, CompactionRequest, CompactionResult, EngineHooks, ImpossibleReason,
    compact_conversation,
};
use crate::ledger::{LedgerWriter, StepUsageReport, TokenPrices, UsageInput};
use crate::state;
use crate::tool_runtime::catalog::{native_definition, sidecar_tool};

/// The deferral notice, byte-exact (L2745).
const QUEUED_NOTICE: &str =
    "Compaction is queued; it runs at the next step boundary or when the run finishes.";

/// The recovery notice written beside the running row (L2802).
const RECOVERY_NOTICE: &str = "Recovering compaction: earlier reasoning is omitted from this one request; dialogue and tool data are preserved. The full transcript remains archived.";

/// The empty-conversation notice (L2754).
const EMPTY_NOTICE: &str = "There is no conversation to compact.";

/// The streamed-entry cells shared by the engine hooks: one entry
/// grows for the whole summarisation with the compaction provenance
/// (the source's `streamedAssistantEntry` + the `internal` merge
/// guard — here separate index cells make the guard structural).
/// Std mutexes: every section is short and never spans an await.
#[derive(Default)]
struct CompactionStream {
    assistant: std::sync::Mutex<Option<usize>>,
    reasoning: std::sync::Mutex<Option<usize>>,
    reasoning_started_at: std::sync::Mutex<Option<i64>>,
}

impl CompactionStream {
    /// The thought block ends at settle (source `flushStreamedEntries`
    /// → `finishStreamedReasoning`): stamp the duration once.
    fn finish_reasoning(&self, state: &mut SessionState) {
        let mut index = self
            .reasoning
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut started = self
            .reasoning_started_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        finish_reasoning_block(state, &mut index, &mut started);
    }
}

/// What both paths share when settling: whose transcript the row and
/// the notices belong to, which provider/model the refusal notice
/// names, the run state the publish carries, and the stream cells to
/// close.
struct SettleContext<'a> {
    row_turn: Option<String>,
    notice_turn: Option<&'a str>,
    provider_id: &'a str,
    model_id: &'a str,
    busy: bool,
    stream: &'a CompactionStream,
}

mod boundary;
mod hooks;
mod settle;
mod standalone;
mod tools;

impl TurnRunner {
    /// `session.compact` on the runner: a busy run defers the request
    /// with the source's notice, an empty conversation notices, and
    /// otherwise the engine runs now against the record. Setup failures
    /// return `Err` for the executor to notice (`Could not compact the
    /// session: …`, L3518); engine failures are notices here, like the
    /// source's inner catch (`Compaction failed: …`).
    pub async fn compact(self: Arc<Self>, recovery: bool) -> Result<(), String> {
        // The queue is stored under the `active_current` lock: a store
        // that observed a busy run happens-before the run's clear, so
        // the drain's take (after the clear) can never miss it — the
        // TOCTOU window between a separate check and store would
        // orphan the request after the run ends.
        let deferred = {
            let active = self
                .active_current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active.is_some() {
                *self
                    .pending_compaction
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(recovery);
                true
            } else {
                false
            }
        };
        if deferred {
            self.defer_compaction().await;
            return Ok(());
        }
        self.compact_standalone(recovery).await
    }

    /// The queued compaction, taken by the run that can now serve it
    /// (one-shot; the store and this take share one lock).
    pub(super) fn take_pending_compaction(&self) -> Option<bool> {
        self.pending_compaction
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// The deferral: the source's `addNotice` (info stays unmarked)
    /// stamped with the running turn, then a publish — the roster
    /// learns the queue at once (L2745-2746).
    async fn defer_compaction(&self) {
        let active_turn = self
            .active_turn_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut state = self.state.lock().await;
        push_scoped_notice(
            &mut state,
            active_turn.as_deref(),
            QUEUED_NOTICE,
            None,
            None,
        );
        let _ = self.save(&mut state);
        self.publish_now(&state, active_turn.as_deref(), None, true);
    }
}
