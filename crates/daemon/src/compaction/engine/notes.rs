//! Note streaming for one slice.

use serde_json::{Value, json};

use super::super::core::{SLICE_MERGE_INSTRUCTION, SLICE_SYSTEM_PROMPT};
use crate::ledger::StepUsageReport;
use crate::sidecar::SidecarDoor;

use super::drain::{build_call, drain_call};
use super::{CompactionRequest, EngineHooks};

/// One bounded summarisation request in the slice chain: notes, never
/// checkpoints. A note request ends either as its text or as the reason
/// it failed - the reason travels up into the refusal notice.
pub(super) enum NotesJob {
    Slice { messages: Vec<Value> },
    Merge { text: String },
}

pub(super) async fn stream_notes(
    door: &SidecarDoor,
    request: &CompactionRequest,
    job: NotesJob,
    max_output: i64,
    on_usage: Option<&(dyn Fn(&StepUsageReport) + Send + Sync)>,
) -> Result<String, String> {
    let (system, messages) = match job {
        NotesJob::Slice { messages } => {
            // An empty instruction adds no message (source falsy check).
            (SLICE_SYSTEM_PROMPT.to_owned(), messages)
        }
        NotesJob::Merge { text } => (
            SLICE_SYSTEM_PROMPT.to_owned(),
            vec![json!({
                "role": "user",
                "content": format!("{SLICE_MERGE_INSTRUCTION}\n\n{text}"),
            })],
        ),
    };
    let call = build_call(request, &system, messages, Some(max_output), Vec::new());
    // Everything here is data: a door failure is a note failure, not a
    // thrown error.
    let drained = drain_call(door, call, EngineHooks::default()).await?;
    if let Some(error) = drained.stream_error {
        return Err(error);
    }
    if let Some(finish) = drained.finish.as_deref()
        && (finish == "error" || finish == "content-filter")
    {
        return Err(format!("the note stream finished as {finish}"));
    }
    // The source fires `onStepUsage` on a successful note only — both
    // failure paths above return before its callback (compaction.ts L873).
    if let Some(report) = &drained.report
        && let Some(on_usage) = on_usage
    {
        on_usage(report);
    }
    let trimmed = drained.text.trim();
    if trimmed.is_empty() {
        return Err("the model returned empty notes".to_owned());
    }
    Ok(trimmed.to_owned())
}
