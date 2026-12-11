//! The main compaction entry: one summarisation request inside the
//! measured budget, with the sliced chain as its fallback.

use serde_json::json;

use super::super::conversation::{
    COMPACTION_SUMMARY_MARKER, append_transcript_archive_reference, continue_message,
};
use super::super::core::{
    COMPACTION_PROMPT, POST_COMPACTION_SETTLED_RATIO, auto_compaction_trigger_tokens,
    estimate_context_tokens, estimate_text_tokens, estimate_tokens,
};
use super::super::projection::{project_transcript, recovery_messages, without_executors};
use crate::sidecar::SidecarDoor;

use super::RECOVERY_SUFFIX;
use super::drain::{build_call, drain_call, interpret_summary, tool_set_to_sidecar};
use super::slicing::{Sliced, compact_by_slicing};
use super::{
    CompactOutcome, CompactionRequest, CompactionResult, EngineHooks, ImpossibleReason, SkipReason,
};

pub async fn compact_conversation(
    door: &SidecarDoor,
    request: CompactionRequest,
    hooks: EngineHooks<'_>,
) -> Result<CompactOutcome, String> {
    let prompt = if request.recovery {
        format!("{COMPACTION_PROMPT}{RECOVERY_SUFFIX}")
    } else {
        COMPACTION_PROMPT.to_owned()
    };
    let prompt_tokens = estimate_text_tokens(&prompt);
    let stripped_tools = without_executors(&request.tools);
    let context_estimate =
        estimate_context_tokens(&request.system, &request.messages, &stripped_tools);
    let request_messages = if request.recovery {
        recovery_messages(request.messages.clone())
    } else {
        request.messages.clone()
    };
    let request_estimate = if request.recovery {
        estimate_context_tokens(&request.system, &request_messages, &stripped_tools)
    } else {
        context_estimate
    };
    // Provider usage is authoritative; the byte estimate only accounts
    // for growth since the last measured request, or cold-starts.
    let estimated_growth = request
        .previous_context_estimate
        .map(|previous| (context_estimate - previous).max(0))
        .unwrap_or(0);
    let mut active_context = request
        .previous_context
        .map(|previous| previous + estimated_growth)
        .unwrap_or(context_estimate);
    if request.recovery {
        // This request has a different prefix: rebase the admission
        // estimate without changing saved provider usage.
        active_context =
            request_estimate.max(active_context - (context_estimate - request_estimate).max(0));
    }
    let estimated_context = active_context + prompt_tokens;
    let window = request.context_window;

    if !request.force {
        // The source's truthy window check: null and zero both mean no
        // budget for an automatic attempt.
        let Some(trigger_window) = window.filter(|value| *value > 0) else {
            return Ok(CompactOutcome::Skipped {
                reason: SkipReason::NoBudget,
            });
        };
        let trigger = auto_compaction_trigger_tokens(trigger_window, prompt_tokens);
        if active_context < trigger {
            return Ok(CompactOutcome::Skipped {
                reason: SkipReason::BelowThreshold,
            });
        }
    }

    // Output ceiling: the caller's limit plus the remaining window.
    let mut output_limits: Vec<i64> = Vec::new();
    if let Some(limit) = request.output_limit.filter(|value| *value > 0) {
        output_limits.push(limit);
    }
    if let (Some(window), Some(previous)) = (window, request.previous_context) {
        let remaining = window - estimated_context;
        // A growth estimate cannot prove overflow: let the provider
        // validate the full request when it disagrees with the last
        // real input measurement.
        output_limits.push(if remaining > 0 || request.recovery {
            remaining
        } else {
            window - previous - prompt_tokens
        });
    }
    let max_output = output_limits.iter().copied().min();
    let window_slack = match (window, request.previous_context) {
        (Some(window), Some(_)) => Some(window - estimated_context),
        _ => None,
    };
    let summary_budget_too_small = max_output
        .is_some_and(|maximum| maximum < 1 || window_slack.is_some_and(|slack| slack < 1024));

    if let Some(maximum) = max_output
        && summary_budget_too_small
    {
        // The full summarisation request does not fit. Try the sliced
        // fallback first - a window smaller than the conversation must
        // degrade, not kill the turn.
        if let Some(window) = window
            && !request.messages.is_empty()
        {
            match compact_by_slicing(door, &request, window, hooks.on_start, hooks.on_usage).await?
            {
                Some(Sliced::Result(result)) => {
                    return Ok(CompactOutcome::Compacted {
                        result: CompactionResult {
                            before_tokens: estimated_context,
                            after_tokens: estimate_context_tokens(
                                &request.system,
                                &result.messages,
                                &stripped_tools,
                            ),
                            ..result
                        },
                    });
                }
                Some(Sliced::Failure(cause)) => {
                    return Ok(CompactOutcome::Impossible {
                        reason: ImpossibleReason::ExceedsWindow,
                        window: Some(window),
                        estimated_tokens: estimated_context,
                        shortfall_tokens: window_slack
                            .map(|slack| (1_024 - slack).max(1))
                            .unwrap_or(1 - maximum),
                        cause: Some(cause),
                    });
                }
                None => {}
            }
        }
        // Report the arithmetic as data; the caller decides what the
        // transcript shows.
        return Ok(CompactOutcome::Impossible {
            reason: ImpossibleReason::ExceedsWindow,
            window,
            estimated_tokens: estimated_context,
            shortfall_tokens: window_slack
                .map(|slack| (1_024 - slack).max(1))
                .unwrap_or(1 - maximum),
            cause: None,
        });
    }

    // The summarisation request: the prompt rides as the final user
    // message, tools as schemas only (nothing can execute).
    let mut call_messages = request_messages.clone();
    call_messages.push(json!({ "role": "user", "content": prompt }));
    let call = build_call(
        &request,
        &request.system,
        call_messages,
        max_output,
        tool_set_to_sidecar(&request.tools),
    );
    // The source fires `onStart` here: after the budget arithmetic, the
    // row exists from the first moment the stream can begin (C3's
    // session hook inserts the running compaction row).
    if let Some(on_start) = hooks.on_start {
        on_start();
    }
    let drained = drain_call(door, call, hooks).await?;
    // One ledger row per model request (`onStepUsage`): fired even when
    // the interpretation below refuses — the source records the step
    // before anyone reads it.
    if let Some(report) = &drained.report
        && let Some(on_usage) = hooks.on_usage
    {
        on_usage(report);
    }
    let summary = interpret_summary(&drained, max_output)?;

    // The checkpoint: conversation data only - system instructions and
    // tool definitions are rebuilt independently by the caller.
    let mut checkpoint_text = format!("{COMPACTION_SUMMARY_MARKER}{summary}");
    if let Some(archive_path) = &request.archive_path {
        checkpoint_text = append_transcript_archive_reference(&checkpoint_text, archive_path);
    }
    let checkpoint = json!({
        "role": "assistant",
        "content": checkpoint_text,
        "providerOptions": { "openbutler": { "compactionCheckpoint": true } },
    });
    // Middle-part budget: the settled share minus the fixed costs
    // (system, tool schemas, checkpoint, continue message).
    let max_middle = window.map(|window| {
        (window as f64 * POST_COMPACTION_SETTLED_RATIO).floor() as i64
            - estimate_text_tokens(&request.system)
            - estimate_tokens(&stripped_tools)
            - estimate_tokens(&checkpoint)
            - estimate_tokens(&continue_message())
    });
    let transcript_source = request.transcript.as_ref().unwrap_or(&request.messages);
    let projected = project_transcript(transcript_source, max_middle);
    let mut messages = Vec::with_capacity(projected.len() + 2);
    messages.push(checkpoint);
    messages.extend(projected);
    messages.push(continue_message());
    let after_tokens = estimate_context_tokens(&request.system, &messages, &stripped_tools);
    if !request.force && after_tokens >= context_estimate {
        // A compaction that does not shrink is not applied.
        return Ok(CompactOutcome::Impossible {
            reason: ImpossibleReason::NoReduction,
            window,
            estimated_tokens: after_tokens,
            shortfall_tokens: 0,
            cause: None,
        });
    }
    Ok(CompactOutcome::Compacted {
        result: CompactionResult {
            summary,
            messages,
            input_tokens: drained
                .usage
                .as_ref()
                .and_then(|usage| usage.input_tokens)
                .map(|tokens| tokens as u64),
            output_tokens: drained
                .usage
                .as_ref()
                .and_then(|usage| usage.output_tokens)
                .map(|tokens| tokens as u64),
            before_tokens: estimated_context,
            after_tokens,
        },
    })
}
