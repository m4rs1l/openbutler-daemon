//! The stream drain: one door stream into the transcript — its
//! outcome, its streamed reply, and the tool calls collected for the
//! host to execute between steps.

use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::Utc;
use openbutler_protocol::entry::{NoticeTone, TurnOutcome};
use openbutler_protocol::sidecar::SidecarEvent;
use serde_json::Value;
use uuid::Uuid;

use super::super::entry::{finish_reasoning_block, grow_assistant, grow_reasoning, push_notice};
use super::super::retry;
use super::super::{CollectedCall, DrainResult, SessionState, TurnRunner};
use crate::ledger::{StepUsageReport, UsageTokens};
use crate::sidecar::{DoorError, Lane};

impl TurnRunner {
    /// Drains one door stream into the transcript: the step's outcome,
    /// its streamed reply, and the tool calls collected for the host to
    /// execute between steps.
    pub(crate) async fn drain(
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
                        // MCP request/response events never ride a call stream.
                        // Host-relay events never ride one either (the door
                        // routes them to the relay hub before dispatch).
                        SidecarEvent::McpTools { .. }
                        | SidecarEvent::McpResult { .. }
                        | SidecarEvent::HostData { .. }
                        | SidecarEvent::HostClose { .. } | SidecarEvent::HostOpenRequest { .. } => {}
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
}
