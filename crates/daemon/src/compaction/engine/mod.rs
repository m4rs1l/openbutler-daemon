//! The compaction engine: one summarisation request inside the measured
//! budget, or a sliced chain when the conversation does not fit its own
//! window - with every refusal carried as data, never as an exception
//! that could lock the owner out of their own chat (the design lesson:
//! a request carrying a small context limit under a far longer conversation
//! can kill every message before it leaves the machine).
//!
//! Source: legacy `compaction.ts` L183-410 (`compactConversation`) and
//! L684-916 (`compactBySlicing`, `streamNotesRequest`), read 2026-11-18.
//!
//! The source's session callbacks map as: `onStart`/`onTextDelta`/
//! `onReasoningDelta` landed with the session hooks (C3a/C3b-2) and
//! `onStepUsage` lands with `EngineHooks::on_usage`, fired per drained
//! request; cancellation (`abortSignal`) has no caller yet and arrives
//! with the same slice.

use serde_json::Value;

use crate::ledger::StepUsageReport;
use openbutler_protocol::sidecar::SidecarProvider;

pub mod drain;
pub mod notes;
pub mod run;
pub mod slicing;

/// The checkpoint instruction's recovery suffix, byte-exact from the
/// source (`compaction.ts` L209).
const RECOVERY_SUFFIX: &str = "\n\nThis is a one-time recovery from a full context window. Earlier raw reasoning is omitted from this request; the most recent reasoning, existing checkpoints, visible dialogue, and all available tool data remain. Historical tool reference strings have been decoded into readable fields without dropping their input or output. Do not invent facts from omitted reasoning. The complete original transcript remains archived.";

/// The synthetic notes message that opens the final sliced request.
const SLICED_NOTES_PREFIX: &str = "Merged continuation notes covering the full transcript before the newest dialogue, produced by summarizing it slice by slice:\n\n";

/// The session hooks the engine fires around and during the main
/// stream - the source's `onStart` / `onTextDelta` /
/// `onReasoningDelta` / `onStepUsage` callbacks in one Copy bundle.
/// The sliced chain reuses `on_usage` (the source's note requests fire
/// `onStepUsage` too) but never the transcript hooks: its note streams
/// stay internal.
#[derive(Default, Clone, Copy)]
/// The callbacks an engine run reports through (row, step, usage).
pub struct EngineHooks<'a> {
    pub on_start: Option<&'a (dyn Fn() + Send + Sync)>,
    pub on_text: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    pub on_reasoning: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    /// One ledger row per drained model request (`onStepUsage`,
    /// compaction.ts L329/L881): fired by the call sites, not by the
    /// stream, because the source's note requests fire it only on
    /// success (L873 returns before the callback).
    pub on_usage: Option<&'a (dyn Fn(&StepUsageReport) + Send + Sync)>,
}

/// Everything one compaction attempt needs. The caller resolves the
/// provider from settings and owns the door; the engine owns the
/// arithmetic and the stream.
#[derive(Debug, Clone)]
/// One compaction request: window budget, transcript, and options.
pub struct CompactionRequest {
    /// Namespaces every call id (`{tag}:{uuid}`) - production uses
    /// `compact`; tests point it at a fake-sidecar behavior.
    pub call_tag: String,
    pub provider: SidecarProvider,
    pub model: String,
    /// Request-level provider options (reasoning/cache metadata).
    pub provider_options: Option<Value>,
    pub system: String,
    pub messages: Vec<Value>,
    /// The active transcript for the checkpoint's view; defaults to
    /// `messages` when absent (source `transcriptMessages`).
    pub transcript: Option<Vec<Value>>,
    /// Tool schemas (ToolSet shape); executors are stripped for every
    /// estimate and never sent - schemas only reach the door.
    pub tools: Value,
    /// Added to the completed checkpoint only; never changes the
    /// summarisation request prefix.
    pub archive_path: Option<String>,
    pub context_window: Option<i64>,
    pub output_limit: Option<i64>,
    pub previous_context: Option<i64>,
    pub previous_context_estimate: Option<i64>,
    /// Manual compaction: skip the trigger and the no-reduction guard.
    pub force: bool,
    /// One-time recovery projection (the documented suffix above).
    pub recovery: bool,
}

/// The result of a compaction attempt as data: a refusal to compact is
/// a fact about the budget and conversation, never an exceptional
/// failure.
#[derive(Debug, Clone, PartialEq)]
/// What a compaction did: applied, skipped, or refused as data.
pub enum CompactOutcome {
    Compacted {
        result: CompactionResult,
    },
    Skipped {
        reason: SkipReason,
    },
    Impossible {
        reason: ImpossibleReason,
        window: Option<i64>,
        estimated_tokens: i64,
        shortfall_tokens: i64,
        cause: Option<String>,
    },
}

/// A compaction that ran: the summary, the messages it produced, the
/// summarisation usage, and the before/after estimates.
#[derive(Debug, Clone, PartialEq)]
/// The applied result: checkpoint text plus the sliced breakdown.
pub struct CompactionResult {
    pub summary: String,
    pub messages: Vec<Value>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub before_tokens: i64,
    pub after_tokens: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Why a compaction skipped without touching the transcript.
pub enum SkipReason {
    NoBudget,
    BelowThreshold,
}

impl SkipReason {
    fn as_str(self) -> &'static str {
        match self {
            SkipReason::NoBudget => "no-budget",
            SkipReason::BelowThreshold => "below-threshold",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Why a compaction refused as data (the refusal is kept, not thrown).
pub enum ImpossibleReason {
    ExceedsWindow,
    NoReduction,
}

impl ImpossibleReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ImpossibleReason::ExceedsWindow => "exceeds-window",
            ImpossibleReason::NoReduction => "no-reduction",
        }
    }
}

/// One summarisation attempt: either the outcome as data, or the
/// engine's own refusal sentences as `Err` (stream errors, cut-off
/// summaries, non-text-only finishes - the caller shows them, the
/// original context was kept).
pub use run::compact_conversation;
