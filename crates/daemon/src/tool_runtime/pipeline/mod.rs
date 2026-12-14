//! The shared tool pipeline: the one path every native tool call takes —
//! gate, denial contract, ledger write-ahead, execution, and result
//! bounding. One definition per tool (`ToolDefinition`), one sequence for
//! all of them (`run_tool_call`); adding a tool never edits this file.
//!
//! The call contract types themselves (context, definition, gate
//! verdicts) live in the leaf `tool_call` module and are re-exported
//! here at their established paths.
//!
//! Sources: legacy `src/tools/registry.ts` — `stopped` (L237),
//! `failClosed` (L286), `proposed` (L303), scope (L310), `autoApproved`
//! (L336), `gateReason` (L349), denials (L366-381), `approved`/`started`
//! (L417), catch (L461-497), `toolOutcome` (L650), `truncatedResult`
//! (L676); `src/tools/timeout.ts` (field, limits, schema injection).

pub mod assess;
pub mod assess_routed;
pub mod run;

pub use crate::tool_call::{
    ApprovalOutcome, AskFuture, AskPort, DEFAULT_TOOL_TIMEOUT_SECONDS, GateDecision, GateReason,
    MAX_TOOL_RESULT_CHARS, MAX_TOOL_TIMEOUT_SECONDS, McpCallContext, TOOL_TIMEOUT_FIELD,
    ToolCallContext, ToolDefinition, ToolFuture, tool_timeout_seconds,
};
pub use assess::{assess, assess_scoped};
pub use assess_routed::assess_routed;
pub use run::{
    CallOutcome, approval_failure, denial_message, denial_result, policy_failure, proposal_failure,
    run_tool_call, stop_result, stopped_result,
};
