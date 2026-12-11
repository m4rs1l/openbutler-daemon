//! The turn loop: admission, the batch loop over door steps, and
//! settlement. Tool execution between steps lives in `execution.rs`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::Utc;
use openbutler_protocol::entry::{NoticeTone, TurnOutcome};
use openbutler_protocol::session::{
    ToolCallRequest, ToolChange, ToolData, ToolEffect, ToolNetwork, ToolOutbound, ToolReversible,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::entry::{finish_user_entry, push_notice, settle_tool_entry};
use super::super::queue::push_user_entry;
use super::super::{
    DEFAULT_APPROVAL_TIMEOUT_SECONDS, MAX_TOOL_STEPS, SessionState, TurnError, TurnReport,
    TurnRequest, TurnRunner,
};
use super::binding::account_is_unrestricted;
use super::settle::BusyGuard;
use crate::ledger::{LedgerWriter, UsageInput};
use crate::sidecar::sidecar_call;
use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::format::format_tool_result;
use crate::tool_runtime::pipeline::{
    ApprovalOutcome, GateDecision, GateReason, ToolCallContext, proposal_failure, run_tool_call,
    stop_result, stopped_result,
};

impl TurnRunner {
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
                if crate::sandbox::lifecycle::agent_computer_on(&self.data_root) {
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
            || crate::sandbox::lifecycle::agent_computer_on(&self.data_root);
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
}
