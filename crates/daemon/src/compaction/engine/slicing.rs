//! The sliced chain: condense slice notes, then one final request.

use serde_json::{Value, json};

use super::super::core::{
    COMPACTION_PROMPT, SLICE_SYSTEM_PROMPT, SLICED_CONDENSE_ROUNDS, SLICED_NOTE_MIN_TOKENS,
    SLICED_NOTES_SHARE, SLICED_TAIL_SHARE, estimate_context_tokens, estimate_text_tokens,
    estimate_tokens,
};
use super::super::projection::without_executors;
use super::super::slicing::split_into_slices;
use crate::ledger::StepUsageReport;
use crate::sidecar::SidecarDoor;

use super::SLICED_NOTES_PREFIX;
use super::notes::{NotesJob, stream_notes};
use super::run::compact_conversation;
use super::{CompactOutcome, CompactionRequest, CompactionResult, EngineHooks};

/// What the sliced chain produced: the final result, or the last
/// reported reason it broke down (travels into the refusal notice so
/// the owner sees WHY the chain stopped - the 2026-11-03 chain failed
/// silently here).
pub(super) enum Sliced {
    Result(CompactionResult),
    Failure(String),
}

/// Map-reduce fallback for a conversation that does not fit its own
/// window: summarise slice by slice inside the budget, condense the
/// notes, and run the final forced checkpoint on those notes plus a
/// verbatim tail of the newest dialogue. Every request in the chain
/// fits the window by construction; any breakdown returns its reason as
/// data.
pub(super) async fn compact_by_slicing(
    door: &SidecarDoor,
    request: &CompactionRequest,
    window: i64,
    on_start: Option<&(dyn Fn() + Send + Sync)>,
    on_usage: Option<&(dyn Fn(&StepUsageReport) + Send + Sync)>,
) -> Result<Option<Sliced>, String> {
    let system_estimate = estimate_text_tokens(&request.system);
    let prompt_estimate = estimate_text_tokens(COMPACTION_PROMPT);
    let instruction_estimate = estimate_text_tokens(SLICE_SYSTEM_PROMPT) + 64;
    let notes_budget = (window as f64 * SLICED_NOTES_SHARE).floor() as i64;
    let note_ceiling = (window as f64 * 0.1).floor() as i64;
    let slice_budget = window - system_estimate - instruction_estimate - notes_budget;
    let hard_cap = window - system_estimate - instruction_estimate - note_ceiling;
    if slice_budget < SLICED_NOTE_MIN_TOKENS {
        return Ok(None);
    }
    let Some(slices) = split_into_slices(&request.messages, slice_budget, hard_cap) else {
        return Ok(None);
    };
    if slices.len() < 2 {
        return Ok(None);
    }
    // The chain fires the hook once, before the first note (the source
    // calls `onStart` here; the nested forced call reuses a no-op).
    if let Some(on_start) = on_start {
        on_start();
    }

    // One transcript row spans the whole chain; the recursion below
    // reuses it instead of opening a second one (C3's hook).
    let note_each = (SLICED_NOTE_MIN_TOKENS.max(notes_budget / slices.len() as i64))
        .min(SLICED_NOTE_MIN_TOKENS.max(note_ceiling));
    let mut notes: Vec<String> = Vec::with_capacity(slices.len());
    for slice in slices {
        let note = stream_notes(
            door,
            request,
            NotesJob::Slice { messages: slice },
            note_each,
            on_usage,
        )
        .await;
        match note {
            Ok(text) => notes.push(text),
            Err(failure) => return Ok(Some(Sliced::Failure(failure))),
        }
    }

    // Condense until the notes fit their share. Bounded rounds; a chain
    // that cannot converge gives up as data rather than looping.
    let mut merged = notes;
    let mut round = 0;
    while round < SLICED_CONDENSE_ROUNDS
        && estimate_text_tokens(&merged.join("\n\n")) > notes_budget
    {
        let chunk_budget = SLICED_NOTE_MIN_TOKENS.max(notes_budget / 2);
        let mut chunks: Vec<Vec<String>> = Vec::new();
        let mut chunk: Vec<String> = Vec::new();
        let mut chunk_size = 0;
        for note in &merged {
            let note_size = estimate_text_tokens(note);
            if !chunk.is_empty() && chunk_size + note_size > chunk_budget {
                chunks.push(std::mem::take(&mut chunk));
                chunk_size = 0;
            }
            chunk.push(note.clone());
            chunk_size += note_size;
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        let mut condensed: Vec<String> = Vec::with_capacity(chunks.len());
        for group in chunks {
            let note = stream_notes(
                door,
                request,
                NotesJob::Merge {
                    text: group.join("\n\n"),
                },
                SLICED_NOTE_MIN_TOKENS
                    .max(notes_budget / 2)
                    .min(note_ceiling),
                on_usage,
            )
            .await;
            match note {
                Ok(text) => condensed.push(text),
                Err(failure) => return Ok(Some(Sliced::Failure(failure))),
            }
        }
        merged = condensed;
        round += 1;
    }
    if estimate_text_tokens(&merged.join("\n\n")) > notes_budget {
        return Ok(None);
    }

    // The newest dialogue travels verbatim, bounded so the final
    // request keeps a quarter of the window for the checkpoint itself.
    let tail_cap = (window
        - system_estimate
        - prompt_estimate
        - notes_budget
        - (window as f64 * 0.25).floor() as i64)
        .max(0);
    let tail_budget = ((window as f64 * SLICED_TAIL_SHARE).floor() as i64).min(tail_cap);
    let mut tail: Vec<Value> = Vec::new();
    let mut tail_size = 0;
    for message in request.messages.iter().rev() {
        let size = estimate_tokens(message);
        if tail_size + size > tail_budget {
            break;
        }
        tail.insert(0, message.clone());
        tail_size += size;
    }

    let mut synthetic = vec![json!({
        "role": "user",
        "content": format!("{SLICED_NOTES_PREFIX}{}", merged.join("\n\n===\n\n")),
    })];
    synthetic.extend(tail);
    let synthetic_size = estimate_context_tokens(
        &request.system,
        &synthetic,
        &without_executors(&request.tools),
    );
    let mut nested = request.clone();
    nested.messages = synthetic;
    nested.previous_context = Some(synthetic_size);
    nested.previous_context_estimate = Some(synthetic_size);
    nested.force = true;
    // The recursion crosses the async boundary through a box; the
    // synthetic request always forces, so it terminates.
    let outcome = {
        // The nested forced call inherits the accounting hook (the source
        // spreads `...options`, keeping `onStepUsage`) while its transcript
        // hooks stay off (`onStart: () => {}` — no second row).
        let nested_hooks = EngineHooks {
            on_usage,
            ..EngineHooks::default()
        };
        Box::pin(compact_conversation(door, nested, nested_hooks)).await?
    };
    Ok(Some(match outcome {
        CompactOutcome::Compacted { result } => Sliced::Result(result),
        CompactOutcome::Impossible { reason, cause, .. } => {
            Sliced::Failure(cause.unwrap_or_else(|| reason.as_str().to_owned()))
        }
        CompactOutcome::Skipped { reason } => Sliced::Failure(reason.as_str().to_owned()),
    }))
}
